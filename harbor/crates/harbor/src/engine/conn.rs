//! The v2 connection: what the server needs from an engine, first-party.
//!
//! One `Db` is opened per process and shared by harbor's pool; each `Conn`
//! is its own engine connection — Send but deliberately not Sync, one
//! executor thread each. Statements are
//! cached parsed-only (a v2 statement is raw parser output; binding happens
//! inside statement_execute), so the cache mitigates the v2 parser's cost
//! without ever holding a stale plan: catalog changes are seen because every
//! execution re-binds.
//!
//! Cancellation: `Interrupt` is a cross-thread handle (the spec commits
//! connection_interrupt to being callable from any thread while another
//! steps the result). It shares a mutex-guarded slot with its Conn: a
//! canceller fires while holding the lock, and `Conn::drop` disconnects and
//! nulls the slot under the same lock — so an interrupt can never land on a
//! freed handle, and a late canceller aims at nothing.
//!
//! What a connection hands out borrows it: a `Stream`, the `Chunk`s it
//! yields and the `Json` caster live no longer than the `Conn`, and the
//! `Reader`s of a chunk no longer than the chunk, so the borrow checker keeps
//! each from outliving the handles it points into. A `Stmt` owns its parse
//! outright and borrows nothing.

use std::cell::RefCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use super::encode::{Json, Reader, Type, result_columns};
use super::{Engine, Error, destroy_value, ffi};

fn str_of(s: &str) -> ffi::str_t {
    ffi::str_t { ptr: s.as_ptr() as *const _, len: s.len() as ffi::idx_t }
}

// ---------------------------------------------------------------------------
// Database: environment + instance, shared by every connection in the pool.
// ---------------------------------------------------------------------------

pub struct Db {
    eng: &'static Engine,
    env: ffi::environment_handle,
    instance: ffi::instance_handle,
}

// The handles are only used to spawn connections (boot, one thread) and to
// tear down (last drop); the engine guards its own instance internally.
unsafe impl Send for Db {}
unsafe impl Sync for Db {}

impl Drop for Db {
    fn drop(&mut self) {
        // Both destructors take a null slot, which a failed open leaves.
        unsafe {
            if let Some(f) = self.eng.api.instance_destroy {
                f(&mut self.instance);
            }
            if let Some(f) = self.eng.api.environment_destroy {
                f(&mut self.env);
            }
        }
    }
}

/// Open a database and the first connection on it. `options` are startup
/// config (name, setting) pairs — the ones a later SET cannot reach.
pub fn open(path: &Path, options: &[(&str, &str)]) -> Result<Conn, Error> {
    let eng = super::engine().map_err(|message| Error { code: ffi::ERROR_API, message })?;
    let api = &eng.api;
    // The engine takes the path as UTF-8; a path that is not would reach it
    // with U+FFFD in place of its bytes, naming a different file.
    let path_text = path.to_str().ok_or_else(|| Error {
        code: ffi::ERROR_INPUT_INVALID,
        message: format!("{}: the database path is not UTF-8", path.display()),
    })?;

    // Dropped on any failure below, destroying whatever was made.
    let mut db = Db { eng, env: std::ptr::null_mut(), instance: std::ptr::null_mut() };
    call!(api, environment_create(&mut db.env));
    let names: Vec<ffi::str_t> = options.iter().map(|(name, _)| str_of(name)).collect();
    let settings: Vec<ffi::str_t> = options.iter().map(|(_, setting)| str_of(setting)).collect();
    let (names_at, settings_at) = match options.is_empty() {
        true => (std::ptr::null(), std::ptr::null()),
        false => (names.as_ptr(), settings.as_ptr()),
    };
    call!(
        api,
        instance_create_with_options(db.env, names_at, settings_at, options.len() as ffi::idx_t, &mut db.instance)
    );
    // Attached under the name its path gives it, as the default database:
    // what `duckdb <path>` opens, and what a connection made after it binds to.
    call!(api, instance_attach(db.instance, std::ptr::null(), &str_of(path_text), std::ptr::null_mut(), true));
    Conn::connect(Arc::new(db))
}

// ---------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------

/// How many distinct statement texts each connection keeps parsed.
const STMT_CACHE_CAP: usize = 64;
// SQL bytes, not an estimate of the engine's AST allocations. Large one-off
// imports still execute, but cannot fill every connection's retained cache.
const STMT_CACHE_BYTES: usize = 1024 * 1024;
const STMT_CACHE_MAX_SQL: usize = 64 * 1024;

pub struct Conn {
    eng: &'static Engine,
    db: Arc<Db>,
    conn: ffi::connection_handle,
    /// The connection's factory, borrowed for the connection's life: the
    /// values, types and casts it makes see its catalog and its settings,
    /// as the statements it runs do.
    factory: ffi::factory_handle,
    /// The cross-thread cancellation slot. A canceller holds this lock
    /// across its connection_interrupt call, and drop holds it across
    /// disconnect — so an interrupt can never land on a freed handle.
    interrupt: Arc<Mutex<Slot>>,
    /// Parsed-statement cache: SQL text → statements, LRU by tick.
    cache: HashMap<String, CacheEntry>,
    cache_bytes: usize,
    tick: u64,
    /// Logical types by the text that names them, made on first use and
    /// destroyed with the connection: JSON (the VARIANT caster's target),
    /// VARIANT, and the types params bind as. A cell, so the caster can be
    /// made through the shared borrow it is lent under.
    types: RefCell<HashMap<String, ffi::logical_type_handle>>,
}

unsafe impl Send for Conn {}

struct CacheEntry {
    /// Arc, so a caller can hold the statements across its own `execute`
    /// calls without pinning the cache map's borrow — and so eviction under
    /// a live run frees nothing early.
    stmts: Arc<Vec<Stmt>>,
    used: u64,
}

impl Conn {
    fn connect(db: Arc<Db>) -> Result<Conn, Error> {
        let eng = db.eng;
        let api = &eng.api;
        let mut conn: ffi::connection_handle = std::ptr::null_mut();
        call!(api, connection_create(db.instance, &mut conn));
        let mut factory: ffi::factory_handle = std::ptr::null_mut();
        let got = (|| -> Result<(), Error> {
            call!(api, connection_get_factory(conn, &mut factory));
            Ok(())
        })();
        if let Err(e) = got {
            if let Some(f) = api.connection_destroy {
                unsafe { f(&mut conn) };
            }
            return Err(e);
        }
        Ok(Conn {
            eng,
            db,
            conn,
            factory,
            interrupt: Arc::new(Mutex::new(Slot(conn))),
            cache: HashMap::new(),
            cache_bytes: 0,
            tick: 0,
            types: RefCell::new(HashMap::new()),
        })
    }

    /// Another connection to the same database — the pool's clone.
    pub fn try_clone(&self) -> Result<Conn, Error> {
        Conn::connect(self.db.clone())
    }

    /// Replace all connection-local state, including transactions, temporary
    /// objects, variables and prepared statements. Keep the cancellation slot
    /// stable: executor registrations already hold handles to this slot.
    pub fn reset(&mut self) -> Result<(), Error> {
        let mut fresh = Self::connect(self.db.clone())?;
        let mut slot = self.interrupt.lock().unwrap_or_else(PoisonError::into_inner);
        // The old connection is dropped with its own slot after the swap.
        // No caller can interrupt either handle during the replacement.
        std::mem::swap(&mut self.conn, &mut fresh.conn);
        std::mem::swap(&mut self.factory, &mut fresh.factory);
        slot.0 = self.conn;
        fresh.interrupt.lock().unwrap_or_else(PoisonError::into_inner).0 = fresh.conn;
        self.cache.clear();
        self.cache_bytes = 0;
        self.tick = 0;
        // The types were made by the old connection's factory; they go out
        // with it.
        fresh.types = std::mem::take(&mut self.types);
        drop(fresh);
        Ok(())
    }

    /// The VARIANT-to-JSON caster for results of this connection, made on
    /// first use and lent for as long as the connection is borrowed. Hand it
    /// to [`encode::emit_cell`](super::encode::emit_cell).
    pub fn json(&self) -> Result<Json<'_>, Error> {
        let ty = self.type_named("JSON")?;
        // The factory and the type are this connection's, and only its
        // drop or a reset destroys them, which the borrow keeps away.
        Ok(unsafe { Json::new(self.factory, ty) })
    }

    /// The logical type `text` names, made by this connection's factory once
    /// and kept: making a type costs about a millisecond, using one
    /// microseconds. A type the catalog holds, such as JSON, is looked up in
    /// the connection's transaction, which refuses inside an aborted one;
    /// nothing is kept of a refusal, and the next call asks again.
    fn type_named(&self, text: &str) -> Result<ffi::logical_type_handle, Error> {
        if let Some(&ty) = self.types.borrow().get(text) {
            return Ok(ty);
        }
        let api = &self.eng.api;
        let mut ty: ffi::logical_type_handle = std::ptr::null_mut();
        call!(api, factory_create_type_from_text(self.factory, &str_of(text), &mut ty));
        self.types.borrow_mut().insert(text.to_string(), ty);
        Ok(ty)
    }

    /// How many logical types this connection has made and keeps.
    #[doc(hidden)]
    pub fn types_kept(&self) -> usize {
        self.types.borrow().len()
    }

    pub fn engine_version(&self) -> &'static str {
        &self.eng.version
    }

    /// The raw function table, for the encoders.
    pub fn api(&self) -> &'static ffi::Api {
        &self.eng.api
    }

    /// Run one statement and return its first column as text, row per entry —
    /// the boot-time helper behind `SELECT version()` and the catalog list.
    pub fn query_strings(&mut self, sql: &str) -> Result<Vec<String>, Error> {
        let api = &self.eng.api;
        let stmts = self.statements(sql)?;
        let mut out = Vec::new();
        for stmt in stmts.iter() {
            // In place, no fetch thread: boot-time helpers read a handful
            // of rows and should not depend on spawn succeeding.
            let Some(Opened { mut fetcher, mut held, columns }) = self.open_result(stmt, &[], |_| true)? else {
                continue;
            };
            // `held` first, then the rest: it is a chunk already taken off
            // the result, not a chunk still to come.
            while let Some(fetched) = match held.take() {
                Some(c) => Some(c),
                None => fetcher.next_chunk()?,
            } {
                let mut chunk = fetched.lent(self);
                let rows = chunk.rows();
                let readers = chunk.readers(columns.len().min(1))?;
                if let (Some(reader), Some((_, ty))) = (readers.first(), columns.first()) {
                    for row in 0..rows {
                        let mut cell = String::new();
                        super::encode::emit_cell(&mut cell, api, None, reader, ty, row)?;
                        // The helper reads VARCHAR columns; strip the JSON
                        // quoting the encoder applies.
                        out.push(
                            serde_json::from_str::<String>(&cell)
                                .unwrap_or_else(|_| cell.trim_matches('"').to_string()),
                        );
                    }
                }
            }
        }
        Ok(out)
    }

    /// The cancellation handle for this connection.
    pub fn interrupt_handle(&self) -> Arc<Interrupt> {
        Arc::new(Interrupt { eng: self.eng, conn: self.interrupt.clone() })
    }

    /// Set one config option, as `SET GLOBAL` does.
    pub fn set_option(&self, name: &str, setting: &str) -> Result<(), Error> {
        let api = &self.eng.api;
        let mut config: ffi::config_handle = std::ptr::null_mut();
        call!(api, instance_get_config(self.db.instance, &mut config));
        call!(api, config_set_option_text(config, &str_of(name), &str_of(setting), ffi::SETTING_SCOPE_GLOBAL));
        Ok(())
    }

    /// Parse a SQL string into its statements. Uncached.
    fn parse(&self, sql: &str) -> Result<Vec<Stmt>, Error> {
        let api = &self.eng.api;
        let c = std::ffi::CString::new(sql)
            .map_err(|_| Error { code: ffi::ERROR_INPUT_INVALID, message: "SQL contains a NUL byte".into() })?;
        let mut iter: ffi::statement_iterator_handle = std::ptr::null_mut();
        // `false`: text that does not parse ran nothing, so the transaction
        // it was sent in stays usable, whatever the engine's policy on errors.
        call!(api, parse_sql(self.conn, c.as_ptr(), false, &mut iter));
        let mut stmts = Vec::new();
        let walked = (|| -> Result<(), Error> {
            loop {
                let mut stmt: ffi::sql_statement_handle = std::ptr::null_mut();
                call!(api, statement_iterator_next(iter, &mut stmt));
                if stmt.is_null() {
                    return Ok(());
                }
                stmts.push(Stmt { eng: self.eng, raw: stmt });
            }
        })();
        if let Some(f) = api.statement_iterator_destroy {
            let mut iter = iter;
            unsafe { f(&mut iter) };
        }
        walked.map(|_| stmts)
    }

    /// The parsed statements for this SQL, from cache or freshly parsed.
    /// Statements are parse-only, so reuse can never see a stale binding.
    pub fn statements(&mut self, sql: &str) -> Result<Arc<Vec<Stmt>>, Error> {
        self.tick += 1;
        if !self.cache.contains_key(sql) {
            let stmts = Arc::new(self.parse(sql)?);
            if sql.len() > STMT_CACHE_MAX_SQL {
                return Ok(stmts);
            }
            while self.cache.len() >= STMT_CACHE_CAP
                || self.cache_bytes + sql.len() > STMT_CACHE_BYTES
            {
                if let Some(oldest) = self
                    .cache
                    .iter()
                    .min_by_key(|(_, e)| e.used)
                    .map(|(k, _)| k.clone())
                {
                    self.cache.remove(&oldest);
                    self.cache_bytes -= oldest.len();
                }
            }
            self.cache_bytes += sql.len();
            self.cache.insert(sql.to_string(), CacheEntry { stmts, used: self.tick });
        }
        let entry = self.cache.get_mut(sql).expect("just inserted");
        entry.used = self.tick;
        Ok(entry.stmts.clone())
    }

    /// Execute one parsed statement into a live result: the Fetcher that
    /// owns it, a chunk already taken off it, and its columns. The shared
    /// front half of `execute` (which pipelines it) and `drain` (which
    /// consumes it in place). None when `wanted`, asked once the statement
    /// is submitted and before any of it runs, says no: the result is
    /// destroyed unrun. `wanted` is told whether the statement is retained
    /// (see `retained`).
    ///
    /// The held chunk is normally None. It is Some only for a statement
    /// that expands to a GROUP of statements — `COPY FROM DATABASE`,
    /// `IMPORT DATABASE` — where the schema cannot be read until the
    /// result-producing member of the group has been prepared, and the
    /// only way to prepare it is to step. That step yields a chunk, and a
    /// chunk cannot be pushed back, so it travels out with the result and
    /// every caller must consume it FIRST. Losing it truncates the result.
    fn open_result(
        &self,
        stmt: &Stmt,
        values: &[ffi::value_handle],
        wanted: impl FnOnce(bool) -> bool,
    ) -> Result<Option<Opened>, Error> {
        let api = &self.eng.api;

        // Params go in as values, positional ($1 = element 0).
        let mut result: ffi::result_handle = std::ptr::null_mut();
        call!(
            api,
            statement_execute(
                self.conn,
                stmt.raw,
                std::ptr::null(),
                values.as_ptr(),
                values.len() as ffi::idx_t,
                &mut result
            )
        );

        // From here the Fetcher owns the result and destroys it on drop.
        let mut fetcher = Fetcher { eng: self.eng, result };

        // Submitting cleared any interrupt aimed at the connection before
        // it, and nothing runs until the result is stepped: an interrupt
        // from here on lands, and one that came before is asked about here.
        if !wanted(retained(api, result)) {
            return Ok(None);
        }

        // Ask first, step only when the engine says the schema waits on a
        // step. The ordinary statement — every SELECT, every INSERT —
        // answers here and never steps on this thread, which matters:
        // next_chunk carries a step budget and falls back to a blocking
        // fetch, and moving that work off the fetch thread would serialise
        // the first chunk against the caller.
        //
        // Keyed on the engine's code, not on the statement type: the set of
        // group-expanding statements is DuckDB's to grow.
        //
        // The fetcher keeps the result alive across both asks.
        match unsafe { result_columns(api, result) } {
            Ok(columns) => Ok(Some(Opened { fetcher, held: None, columns })),
            Err(first) if first.code == ffi::ERROR_INPUT_METADATA_DEFERRED => {
                // A step that fails carries the REAL complaint — the group's
                // own error, the one naming the table or the file. The
                // deferral above is only how it reached us, so it is dropped
                // rather than reported over the top of it.
                let held = fetcher.next_chunk()?;
                let columns = unsafe { result_columns(api, result) }?;
                Ok(Some(Opened { fetcher, held, columns }))
            }
            Err(e) => Err(e),
        }
    }

    /// Mark each [`Param::Document`] the statement aims at a VARIANT. One bind
    /// pass asks the engine what type every parameter expects; its answer is
    /// keyed by parameter number, and a number used against two types
    /// expects none. Nothing is asked when no parameter is a document, which
    /// is nearly every statement, and nothing is kept: the answer follows the
    /// catalog, and the statement cache holds parses only. A bind that fails
    /// marks nothing, and the statement reports the failure itself.
    fn aim_documents(&self, stmt: &Stmt, params: &mut [Param]) {
        if !params.iter().any(|p| matches!(p, Param::Document { .. })) {
            return;
        }
        let api = &self.eng.api;
        let mut schema: ffi::schema_handle = std::ptr::null_mut();
        let mut expects: ffi::schema_handle = std::ptr::null_mut();
        let _ = (|| -> Result<(), Error> {
            call!(api, statement_bind(self.conn, stmt.raw, &mut schema, &mut expects));
            if expects.is_null() {
                return Ok(());
            }
            let mut count: ffi::idx_t = 0;
            call!(api, schema_get_count(expects, &mut count));
            for i in 0..count {
                let mut name = ffi::identifier_t { ptr: std::ptr::null(), len: 0 };
                let mut ty: ffi::logical_type_handle = std::ptr::null_mut();
                call!(api, schema_get_field(expects, i, &mut name, &mut ty));
                let mut id: ffi::LOGICAL_TYPE_ID = 0;
                call!(api, logical_type_get_id(ty, &mut id));
                if id != ffi::LOGICAL_TYPE_ID_VARIANT {
                    continue;
                }
                // "1", "2", …: a named parameter is none of ours.
                let Ok(n) = unsafe { super::str_view(&name) }.parse::<usize>() else { continue };
                if let Some(Param::Document { variant, .. }) = n.checked_sub(1).and_then(|at| params.get_mut(at)) {
                    *variant = true;
                }
            }
            Ok(())
        })();
        if let Some(d) = api.schema_destroy {
            for s in [&mut schema, &mut expects] {
                if !s.is_null() {
                    unsafe { d(s) };
                }
            }
        }
    }

    /// Build the statement's params as engine values, a document aimed at a
    /// VARIANT as the document. Nothing has run when this returns.
    ///
    /// The engine drops an interrupt that lands during the bind pass or the
    /// casts, so a caller that can be cancelled looks again between this and
    /// [`Conn::execute`].
    pub fn bind(&mut self, stmt: &Stmt, params: &mut [Param]) -> Result<Bound, Error> {
        self.aim_documents(stmt, params);
        let mut bound = Bound { eng: self.eng, values: Vec::with_capacity(params.len()) };
        for p in params.iter() {
            bound.values.push(self.value_of(p)?);
        }
        Ok(bound)
    }

    /// One param as an engine value, which the caller destroys.
    fn value_of(&mut self, param: &Param) -> Result<ffi::value_handle, Error> {
        let api = &self.eng.api;
        let factory = self.factory;
        let mut out: ffi::value_handle = std::ptr::null_mut();
        match param {
            // Untyped, as DuckDB's own `EXECUTE p(NULL)` binds it: the
            // statement's inference types it, so `coalesce(?, 'x')` is 'x'.
            Param::Null => {
                let null = self.type_named("\"NULL\"")?;
                call!(api, value_create_null(factory, null, &mut out));
            }
            Param::Bool(b) => call!(api, value_create_bool(factory, *b, &mut out)),
            Param::I64(i) => call!(api, value_create_bigint(factory, *i, &mut out)),
            Param::U64(u) => call!(api, value_create_ubigint(factory, *u, &mut out)),
            Param::F64(f) => call!(api, value_create_double(factory, *f, &mut out)),
            Param::Text(s) => call!(api, value_create_varchar(factory, &str_of(s), &mut out)),
            Param::Document { text, variant } => {
                call!(api, value_create_varchar(factory, &str_of(text), &mut out));
                // The text is a document, and the engine reads text cast to
                // VARIANT as a string; read through JSON it is the document.
                // A cast that fails leaves the text, and the statement
                // reports what is wrong.
                let types = match variant {
                    true => self.type_named("JSON").and_then(|j| Ok([j, self.type_named("VARIANT")?])),
                    false => return Ok(out),
                };
                if let Ok(doc) = types.and_then(|t| cast_through(api, factory, out, &t)) {
                    destroy_value(api, out);
                    out = doc;
                }
            }
        }
        Ok(out)
    }

    /// Execute one parsed statement as a pipelined stream. The statement is
    /// borrowed, not consumed; the values are released once it has started.
    ///
    /// `wanted` is asked once the statement is submitted and before any of
    /// it runs, and None says it answered no and nothing ran. An interrupt
    /// that reaches the connection before submission is dropped by the
    /// engine, so a caller that can be cancelled asks there, and one that
    /// cancels after it is heard. It is told whether the statement is
    /// retained: run to its end before its first chunk comes back.
    pub fn execute(
        &self,
        stmt: &Stmt,
        bound: Bound,
        wanted: impl FnOnce(bool) -> bool,
    ) -> Result<Option<Stream<'_>>, Error> {
        let opened = self.open_result(stmt, &bound.values, wanted);
        drop(bound);
        let Some(Opened { fetcher, held: pending, columns }) = opened? else {
            return Ok(None);
        };
        let (tx, rx) = mpsc::sync_channel(PREFETCH);
        let join = thread::Builder::new()
            .name("harbor-fetch".into())
            .spawn(move || fetcher.run(tx))
            .map_err(|e| Error {
                code: ffi::ERROR_API,
                message: format!("could not spawn fetch thread: {e}"),
            })?;
        Ok(Some(Stream {
            columns,
            pending,
            rx: Some(rx),
            join: Some(join),
            interrupt: Interrupt { eng: self.eng, conn: self.interrupt.clone() },
            _conn: PhantomData,
        }))
    }

    /// Execute one parsed statement and run it to its end in place, no
    /// thread and no schema. For results nobody reads — resets, settings,
    /// side effects — the pipeline is pure overhead: a spawn and a join to
    /// stream chunks that will be discarded.
    pub fn drain(&self, stmt: &Stmt) -> Result<(), Error> {
        let api = &self.eng.api;
        let mut result: ffi::result_handle = std::ptr::null_mut();
        call!(api, statement_execute(self.conn, stmt.raw, std::ptr::null(), std::ptr::null(), 0, &mut result));
        let fetcher = Fetcher { eng: self.eng, result };
        let mut changed: ffi::idx_t = 0;
        call!(api, result_drain(fetcher.result, &mut changed));
        Ok(())
    }

    /// Parse and run a whole SQL string, draining every result: SETs,
    /// ROLLBACK, CHECKPOINT. Goes through the statement cache: the per-job ROLLBACK reset runs
    /// this constantly with identical text.
    pub fn execute_batch(&mut self, sql: &str) -> Result<(), Error> {
        let stmts = self.statements(sql)?;
        for stmt in stmts.iter() {
            self.drain(stmt)?;
        }
        Ok(())
    }

    /// Leave the open transaction aborted, as the engine leaves one whose
    /// statement it interrupted: every statement after this one fails with
    /// "Current transaction is aborted (please ROLLBACK)" until a ROLLBACK.
    /// A statement that fails is what aborts a transaction, so one is run and
    /// its error dropped. In autocommit it leaves nothing behind, and an
    /// interrupt still pending from before it does not reach it: the engine
    /// clears that as the statement starts.
    pub fn abort_transaction(&mut self) {
        let _ = self.execute_batch("SELECT error('cancelled')");
    }

    /// Whether the open transaction is aborted, asked the one way the engine
    /// answers: an aborted transaction fails every statement, and nothing
    /// else fails this one. The caller rules out its own interrupt, which
    /// fails it too. With no transaction open, or a healthy one, it answers.
    pub fn transaction_aborted(&mut self) -> bool {
        self.execute_batch("SELECT 1").is_err()
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.cache.clear();
        if let Some(f) = self.eng.api.logical_type_destroy {
            for (_, mut ty) in self.types.get_mut().drain() {
                unsafe { f(&mut ty) };
            }
        }
        // Disconnect under the interrupt lock: a canceller mid-call finishes
        // against the live handle first, and every later one sees null.
        let mut slot = self.interrupt.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            if let Some(f) = self.eng.api.connection_destroy {
                f(&mut self.conn);
            }
        }
        slot.0 = std::ptr::null_mut();
    }
}

/// A result just opened: the Fetcher that owns it, a chunk already taken off
/// it (see [`Conn::open_result`]), and its columns.
struct Opened {
    fetcher: Fetcher,
    held: Option<Fetched>,
    columns: Vec<(String, Type)>,
}

/// Whether the engine runs the result's statement to its end before it
/// hands back a chunk. It does for every statement but a SELECT with a query
/// result (the engine's `StreamsByDefault`): an INSERT, its RETURNING rows
/// included, has run, and in autocommit committed, by the time its first
/// chunk or its end comes back, and an interrupt that reaches it after that
/// stops nothing. So whether a cancel stopped one is known only from that
/// first fetch. A result that cannot say is taken as retained.
fn retained(api: &ffi::Api, result: ffi::result_handle) -> bool {
    let streams = || -> Result<bool, Error> {
        let mut statement: ffi::STATEMENT_TYPE = ffi::STATEMENT_TYPE_INVALID;
        call!(api, result_get_statement_type(result, &mut statement));
        if statement != ffi::STATEMENT_TYPE_SELECT {
            return Ok(false);
        }
        let mut returns: ffi::RESULT_TYPE = ffi::RESULT_TYPE_NOTHING;
        call!(api, result_get_result_type(result, &mut returns));
        Ok(returns == ffi::RESULT_TYPE_QUERY_RESULT)
    };
    !streams().unwrap_or(false)
}

/// A statement's params as engine values, positional, from [`Conn::bind`].
pub struct Bound {
    eng: &'static Engine,
    values: Vec<ffi::value_handle>,
}

impl Drop for Bound {
    fn drop(&mut self) {
        for v in self.values.drain(..) {
            destroy_value(&self.eng.api, v);
        }
    }
}

/// An owned parsed statement. The spec makes each statement the parse yields
/// independently owned, and statement_execute runs a copy of it, so it
/// borrows nothing: not the connection that parsed it, nor one that runs it.
pub struct Stmt {
    eng: &'static Engine,
    raw: ffi::sql_statement_handle,
}

// Immutable after parse; statement_execute borrows and runs a copy. The
// handle crosses threads only inside its owning Conn.
unsafe impl Send for Stmt {}
unsafe impl Sync for Stmt {}

impl Drop for Stmt {
    fn drop(&mut self) {
        unsafe {
            if let Some(f) = self.eng.api.sql_statement_destroy {
                f(&mut self.raw);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming result
// ---------------------------------------------------------------------------

/// Chunks buffered between the fetch thread and the consumer. Enough that
/// the fetch thread can run ahead while the consumer encodes, small enough
/// to bound memory: a chunk is at most 2048 rows.
const PREFETCH: usize = 4;

/// A live result, drained by a dedicated fetch thread and consumed here as
/// a channel of chunks. Drop promptly — while the result lives, the
/// connection refuses new statements.
///
/// The pipeline is the point: on one thread, every fetch stall — above all
/// the engine's 20ms WaitForTask nap between chunks — would sit on the
/// critical path, and every encode would run with the engine idle. With a
/// fetch thread, the engine produces chunk
/// N+1 (on its full worker pool) while the consumer encodes chunk N; a
/// nap only costs wall time when the consumer has nothing left to chew.
///
/// It borrows its Conn for `'c`: the fetch thread steps a result of that
/// connection, and the connection is not dropped or reset under it.
pub struct Stream<'c> {
    /// The result's columns. Public so a caller can `mem::take` them and
    /// keep them across the mutable borrows the chunk loop needs.
    pub columns: Vec<(String, Type)>,
    /// A chunk already taken off the result before the fetch thread got
    /// it — see open_result. Handed out before anything from the channel,
    /// because it came off the result first; a stream that skipped it
    /// would drop its own opening rows.
    pending: Option<Fetched>,
    /// Taken on the stream's terminal message (end or error) and on drop —
    /// dropping the receiver is what makes the fetch thread's next send
    /// fail and stop fetching.
    rx: Option<mpsc::Receiver<Result<Option<Fetched>, Error>>>,
    join: Option<thread::JoinHandle<()>>,
    /// Fired on drop when the fetch thread is still mid-query: an
    /// abandoned stream must not leave the fetch thread blocked inside the
    /// engine, because the result it holds keeps the connection refusing
    /// statements. The engine clears the flag at the next query's start
    /// (ClientContext::InitialCleanup), so a stray interrupt cannot poison
    /// the statement after this one.
    ///
    /// The stream cannot outlive its Conn, whose drop nulls the interrupt
    /// slot: after that an abandoned stream's join would wait for the
    /// query's natural end, uninterruptible.
    interrupt: Interrupt,
    _conn: PhantomData<&'c Conn>,
}

impl<'c> Stream<'c> {
    /// The next chunk, or None at end-of-stream. An interrupted query
    /// surfaces here as ERROR_RUNTIME_INTERRUPT.
    ///
    /// End-of-stream is an explicit message, not the channel closing: a
    /// fetch thread that dies without saying goodbye — a panic, above all —
    /// must surface as an error, never as a clean end. The alternative is
    /// the worst failure a result stream can have: a truncated result
    /// wearing a well-formed end record.
    pub fn next_chunk(&mut self) -> Result<Option<Chunk<'c>>, Error> {
        if let Some(fetched) = self.pending.take() {
            return Ok(Some(Chunk { fetched, _conn: PhantomData }));
        }
        let Some(rx) = self.rx.as_ref() else {
            return Ok(None);
        };
        match rx.recv() {
            Ok(Ok(Some(fetched))) => Ok(Some(Chunk { fetched, _conn: PhantomData })),
            Ok(Ok(None)) => {
                self.rx = None;
                Ok(None)
            }
            Ok(Err(e)) => {
                self.rx = None;
                Err(e)
            }
            Err(mpsc::RecvError) => {
                self.rx = None;
                Err(Error {
                    code: ffi::ERROR_API,
                    message: "the fetch thread died mid-stream".to_string(),
                })
            }
        }
    }

    /// The error to report when encoding a cell of this stream failed with
    /// `cell`: the statement's own error when one is waiting behind it, else
    /// `cell`, since a cell can fail because the statement already has. The
    /// query is interrupted first, so the wait for the fetch thread's last
    /// word is short.
    pub fn error_after(&mut self, cell: Error) -> Error {
        self.pending = None;
        self.interrupt.interrupt();
        loop {
            match self.next_chunk() {
                Ok(Some(_)) => {}
                Ok(None) => return cell,
                Err(e) if e.code == ffi::ERROR_RUNTIME_INTERRUPT => return cell,
                Err(e) => return e,
            }
        }
    }

    /// Interrupt the statement and say whether it had run past the
    /// interrupt already: its first fetch came back as a chunk, as its end
    /// or as an error of its own, not as the interrupt. For a stream given
    /// up before it was read.
    pub fn stop(&mut self) -> bool {
        self.interrupt.interrupt();
        self.next_chunk().map_or_else(|e| !e.interrupted(), |_| true)
    }
}

impl Drop for Stream<'_> {
    fn drop(&mut self) {
        // Close the channel first: the fetch thread's next send fails and
        // it destroys the result. If it is still inside the engine —
        // blocked in a fetch, or mid-computation — interrupt so it comes
        // back promptly; a fully drained stream's thread has already
        // exited and the join is instant.
        self.rx.take();
        if let Some(join) = self.join.take() {
            if !join.is_finished() {
                self.interrupt.interrupt();
            }
            let _ = join.join();
        }
    }
}

/// The fetch thread's half of a Stream: exclusive owner of the result
/// handle. The result is single-consumer by spec — moving it wholesale to
/// one thread is exactly the contract.
struct Fetcher {
    eng: &'static Engine,
    result: ffi::result_handle,
}

// The result handle is owned exclusively by the fetch thread once spawned;
// nothing else touches it.
unsafe impl Send for Fetcher {}

impl Fetcher {
    /// Fetch until end, error, or the consumer hangs up. End-of-stream and
    /// an error are explicit messages, and a panic out of the FFI takes the
    /// channel down with it, which the consumer reads as a dead thread (see
    /// Stream::next_chunk); the unwind has printed its own message.
    fn run(self, tx: mpsc::SyncSender<Result<Option<Fetched>, Error>>) {
        let mut this = std::panic::AssertUnwindSafe(self);
        let _ = std::panic::catch_unwind(move || {
            loop {
                match this.next_chunk() {
                    Ok(Some(chunk)) => {
                        if tx.send(Ok(Some(chunk))).is_err() {
                            return;
                        }
                    }
                    terminal => {
                        let _ = tx.send(terminal);
                        return;
                    }
                }
            }
            // `this` (and the tx clone it captured) drop here: the result
            // is destroyed before the thread exits, on unwind included.
        });
    }

    /// The next chunk, or None at end-of-stream. An interrupted query
    /// surfaces here as ERROR_RUNTIME_INTERRUPT.
    ///
    /// Driven through result_step, with a time-budgeted fallback to
    /// result_fetch_chunk. The two primitives fail in opposite ways. The
    /// blocking fetch engages the engine's full worker pool but parks in
    /// Executor::WaitForTask whenever it has no runnable task — a bounded
    /// 20ms condition wait signalled on task reschedule, not on
    /// chunk-became-ready — and on a streaming query those naps gate
    /// production. Stepping never naps, and on this dedicated thread the
    /// engine work each step runs overlaps the consumer's encoding on
    /// another core — but a step is one bounded work unit on THIS thread
    /// only, so a compute-heavy pipeline driven entirely by steps executes
    /// serially (measured 17x slower on a wide aggregation).
    ///
    /// Hence the time budget, per chunk: a streaming producer hands back
    /// its chunk in tens of microseconds of stepping and never trips it; a
    /// chunk still unproduced after the budget marks a compute phase, and
    /// the blocking fetch takes over — full parallelism, one nap, and at
    /// most a budget's worth of serial work lost per chunk, on a query
    /// shape with few chunks. The budget is per next_chunk call, so a
    /// heavy phase followed by a streaming tail (a big sort, say) pays it
    /// only while the phase lasts and steps again from the next chunk on.
    /// Counting steps does not work as a budget: a step's work unit is far
    /// smaller than a chunk's production, so any count small enough to
    /// protect heavy queries trips constantly on streaming ones.
    fn next_chunk(&mut self) -> Result<Option<Fetched>, Error> {
        use std::time::{Duration, Instant};
        // Sized to clear a streaming query's most expensive chunk — the
        // first, which carries execution start-up (measured ~2ms on shapes
        // that produce every later chunk in tens of microseconds). Tripping
        // the budget costs a ~20ms nap in the blocking fetch, so a
        // too-tight budget taxes exactly the queries it exists to protect.
        const STEP_BUDGET: Duration = Duration::from_millis(5);
        // How many steps between clock checks; a step is well under a
        // microsecond of overhead, the clock read is not free.
        const CLOCK_EVERY: u32 = 64;
        let api = &self.eng.api;
        let Some(step) = api.result_step else {
            return self.next_chunk_blocking();
        };
        let start = Instant::now();
        let mut n = 0u32;
        loop {
            let mut chunk: ffi::data_chunk_handle = std::ptr::null_mut();
            let mut status: ffi::RESULT_STEP_STATUS = ffi::RESULT_STEP_STATUS_WAITING;
            let mut err: ffi::error_info_handle = std::ptr::null_mut();
            let code = unsafe { step(self.result, &mut chunk, &mut status, &mut err) };
            if code != ffi::ERROR_NONE {
                return Err(unsafe { Error::take(api, code, err) });
            }
            match status {
                ffi::RESULT_STEP_STATUS_CHUNK => return self.sized(chunk),
                ffi::RESULT_STEP_STATUS_FINISHED => return Ok(None),
                // The same shape result_fetch_chunk reports for a cancelled
                // query: the code the callers key on, with the engine's
                // rendering of the InterruptException it would have thrown.
                ffi::RESULT_STEP_STATUS_CANCELLED => {
                    return Err(Error {
                        code: ffi::ERROR_RUNTIME_INTERRUPT,
                        message: "INTERRUPT Error: Interrupted!".to_string(),
                    });
                }
                _ => std::thread::yield_now(),
            }
            n += 1;
            if n.is_multiple_of(CLOCK_EVERY) && start.elapsed() >= STEP_BUDGET {
                return self.next_chunk_blocking();
            }
        }
    }

    /// The engine's own blocking fetch: full worker-pool parallelism, at
    /// the cost of the WaitForTask nap. The heavy-shape half of
    /// next_chunk, and the whole path for a build without result_step.
    fn next_chunk_blocking(&mut self) -> Result<Option<Fetched>, Error> {
        let api = &self.eng.api;
        let mut chunk: ffi::data_chunk_handle = std::ptr::null_mut();
        call!(api, result_fetch_chunk(self.result, &mut chunk));
        if chunk.is_null() {
            return Ok(None);
        }
        self.sized(chunk)
    }

    /// Wrap a non-null chunk handle with its row count.
    fn sized(&self, mut chunk: ffi::data_chunk_handle) -> Result<Option<Fetched>, Error> {
        let api = &self.eng.api;
        let mut rows: ffi::idx_t = 0;
        let sized = (|| -> Result<(), Error> {
            call!(api, data_chunk_get_size(chunk, &mut rows));
            Ok(())
        })();
        match sized {
            Ok(()) => Ok(Some(Fetched { eng: self.eng, raw: chunk, rows: rows as usize })),
            Err(e) => {
                if let Some(f) = api.data_chunk_destroy {
                    unsafe { f(&mut chunk) };
                }
                Err(e)
            }
        }
    }
}

impl Drop for Fetcher {
    fn drop(&mut self) {
        unsafe {
            if let Some(f) = self.eng.api.result_destroy {
                f(&mut self.result);
            }
        }
    }
}

/// A chunk of rows as the fetcher takes it off the result: caller-owned by
/// the spec, and tied to nothing yet, so the fetch thread can carry it to
/// the stream, which lends it out as a [`Chunk`].
struct Fetched {
    eng: &'static Engine,
    raw: ffi::data_chunk_handle,
    rows: usize,
}

// Owned exclusively by whoever holds it; the fetch thread produces chunks
// and hands them across the channel to the consumer.
unsafe impl Send for Fetched {}

impl Fetched {
    /// The chunk, borrowing the connection whose result it came off.
    fn lent(self, _conn: &Conn) -> Chunk<'_> {
        Chunk { fetched: self, _conn: PhantomData }
    }
}

impl Drop for Fetched {
    fn drop(&mut self) {
        unsafe {
            if let Some(f) = self.eng.api.data_chunk_destroy {
                f(&mut self.raw);
            }
        }
    }
}

/// One caller-owned chunk of rows, which borrows the connection whose result
/// it came off for `'c`: its vectors can pin blocks of that connection's
/// database (an overflow string's, say), so it goes before the connection
/// does.
pub struct Chunk<'c> {
    fetched: Fetched,
    _conn: PhantomData<&'c Conn>,
}

impl Chunk<'_> {
    /// How many rows the chunk holds.
    pub fn rows(&self) -> usize {
        self.fetched.rows
    }

    /// Build the readers for the chunk's columns. They borrow the chunk,
    /// mutably: reading a vector can reshape it in place (a flatten, or a
    /// dictionary's child flattened), which would leave an earlier reader's
    /// pointers dangling.
    pub fn readers(&mut self, count: usize) -> Result<Vec<Reader<'_>>, Error> {
        let api = &self.fetched.eng.api;
        let mut readers = Vec::with_capacity(count);
        for i in 0..count {
            let mut vector: ffi::vector_handle = std::ptr::null_mut();
            call!(api, data_chunk_get_vector(self.fetched.raw, i as ffi::idx_t, &mut vector));
            // Borrowed from this chunk, which the readers borrow in turn.
            readers.push(unsafe { Reader::of(api, vector) }?);
        }
        Ok(readers)
    }
}

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

/// A connection handle as the cancellation slot holds it, null once the
/// connection is gone.
struct Slot(ffi::connection_handle);

// The spec commits connection_interrupt to any-thread use, and the slot's
// lock keeps the handle alive across each call.
unsafe impl Send for Slot {}

/// Cross-thread cancellation for one connection.
pub struct Interrupt {
    eng: &'static Engine,
    conn: Arc<Mutex<Slot>>,
}

impl Interrupt {
    /// Interrupt whatever runs on the connection right now. A no-op when
    /// nothing does, or when the connection is already gone. Held under the
    /// same lock Conn::drop disconnects under, so the handle it fires at is
    /// alive for the duration of the call; connection_interrupt only sets a
    /// flag, so the hold is momentary.
    pub fn interrupt(&self) {
        let slot = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.0.is_null() {
            return;
        }
        if let Some(f) = self.eng.api.connection_interrupt {
            let mut err: ffi::error_info_handle = std::ptr::null_mut();
            unsafe { f(slot.0, &mut err) };
            if !err.is_null()
                && let Some(d) = self.eng.api.error_info_destroy
            {
                unsafe { d(&mut err) };
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

/// A client-supplied statement parameter — the JSON-reachable values.
#[derive(Clone, Debug)]
pub enum Param {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Text(String),
    /// An object or an array, as its JSON text. `variant` says the statement
    /// aims it at a VARIANT ([`Conn::bind`]), where it is bound as
    /// the document; anywhere else it is bound as the text, a VARCHAR.
    Document { text: String, variant: bool },
}

/// `value` cast to each type in turn, as a value of its own; `value` and the
/// types are borrowed.
fn cast_through(
    api: &ffi::Api,
    factory: ffi::factory_handle,
    value: ffi::value_handle,
    types: &[ffi::logical_type_handle],
) -> Result<ffi::value_handle, Error> {
    let mut held = value;
    for ty in types {
        let mut next: ffi::value_handle = std::ptr::null_mut();
        let cast = (|| -> Result<(), Error> {
            call!(api, value_cast(factory, held, *ty, &mut next));
            Ok(())
        })();
        if held != value {
            destroy_value(api, held);
        }
        cast?;
        held = next;
    }
    Ok(held)
}
