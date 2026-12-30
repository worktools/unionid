use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::control::ExecutionControl;
use crate::db::QueryRowSink;
use crate::metrics::{MetricOperation, MetricsRegistry, MetricsSnapshot};
use crate::observability::{
    EventInput, ObserverConfig, ObserverRegistry, RequestObserver, RequestOperation,
    duration_micros,
};
use crate::protocol::{
    MAX_INTROSPECTION_BYTES, MAX_REQUEST_ID_BYTES, ReceiptOperation, ReceiptOperationResult,
    Request as ProtocolRequest, Response as ProtocolResponse, VERSION, supported_version,
};
use crate::{Engine, Error, QueryResponse};

mod retention;
pub use retention::{
    ReceiptRetentionSchedule, ReceiptRetentionState, ReceiptRetentionStatus, ReceiptRetentionWorker,
};

pub const MAX_FRAME_BYTES: usize = crate::syntax::MAX_SOURCE_BYTES * 6 + 256;
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CONNECTIONS: usize = 64;
pub const MAX_CONCURRENT_READS: usize = 8;
pub const MAX_READ_OPERATIONS: usize = 64;
pub const MAX_OPERATION_TOMBSTONES: usize = 256;
pub const OPERATION_TOMBSTONE_TTL: Duration = Duration::from_secs(60);
const CONNECTION_POLL: Duration = Duration::from_millis(100);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
pub const EXECUTION_TIMEOUT: Duration = Duration::from_secs(25);
pub const DEFAULT_HTTP_REQUEST_TIMEOUT_MS: u64 = 10_000;
pub const MAX_HTTP_REQUEST_TIMEOUT_MS: u64 = 25_000;
pub const DEFAULT_IDLE_CLOSE_SECS: u64 = 300;
pub const DEFAULT_MULTI_DB_REDB_CACHE_MB: usize = 4;
pub const MAX_REDB_CACHE_MB: usize = 16_384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpServerOptions {
    pub addr: String,
    pub no_tcp: bool,
    pub request_timeout_ms: u64,
    pub auth_token_env: Option<String>,
    pub worker_threads: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub addr: String,
    pub db_path: Option<PathBuf>,
    pub db_dir: Option<PathBuf>,
    pub tokens_file: Option<PathBuf>,
    pub tokens_env: Option<String>,
    pub admin_token_env: Option<String>,
    pub idle_close_secs: u64,
    pub redb_cache_mb: Option<usize>,
    pub wal_path: Option<PathBuf>,
    pub snapshot_path: Option<PathBuf>,
    pub snapshot_every: usize,
    pub read_only: bool,
    pub retention: Option<ReceiptRetentionSchedule>,
    pub http: Option<HttpServerOptions>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerStats {
    pub accepted_connections: usize,
    pub rejected_connections: usize,
    pub requests: usize,
    pub failed_requests: usize,
    pub concurrency: ConcurrencyStats,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConcurrencyStats {
    pub active_reads: usize,
    pub queued_reads: usize,
    pub active_writes: usize,
    pub queued_writes: usize,
    pub peak_active_reads: usize,
    pub max_active_reads: usize,
    pub registered_operations: usize,
    pub queued_operations: usize,
    pub executing_operations: usize,
    pub emitting_operations: usize,
    pub cancelling_operations: usize,
    pub cancelled_operations: usize,
    pub max_read_operations: usize,
    pub read_admissions: u64,
    pub read_queue_wait_micros: u64,
    pub max_read_queue_wait_micros: u64,
    pub write_admissions: u64,
    pub write_queue_wait_micros: u64,
    pub max_write_queue_wait_micros: u64,
}

#[derive(Clone)]
pub struct ConcurrentEngine {
    inner: Arc<ConcurrentEngineInner>,
}

struct ConcurrentEngineInner {
    retention_running: AtomicBool,
    read_only: AtomicBool,
    engine: Mutex<Engine>,
    read_slots: Mutex<usize>,
    read_ready: Condvar,
    active_reads: AtomicUsize,
    queued_reads: AtomicUsize,
    active_writes: AtomicUsize,
    queued_writes: AtomicUsize,
    peak_active_reads: AtomicUsize,
    cancelled_operations: AtomicUsize,
    read_admissions: AtomicU64,
    read_queue_wait_micros: AtomicU64,
    max_read_queue_wait_micros: AtomicU64,
    write_admissions: AtomicU64,
    write_queue_wait_micros: AtomicU64,
    max_write_queue_wait_micros: AtomicU64,
    operations: Mutex<OperationRegistry>,
    metrics: MetricsRegistry,
    observer: Option<ObserverRegistry>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperationOutcome {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CancelStatus {
    Accepted,
    AlreadyTerminal,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CancelResult {
    pub status: CancelStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<OperationOutcome>,
}

#[derive(Clone, Copy)]
enum OperationPhase {
    Registered,
    Queued,
    Executing,
    Emitting,
    Cancelling,
}

struct OperationEntry {
    phase: OperationPhase,
    cancelled: Arc<AtomicBool>,
}

struct OperationTombstone {
    id: String,
    outcome: OperationOutcome,
    completed: Instant,
}

#[derive(Default)]
struct OperationRegistry {
    active: BTreeMap<String, OperationEntry>,
    terminal: VecDeque<OperationTombstone>,
}

#[must_use = "a registered read must be started or explicitly dropped"]
pub struct ReadOperation {
    engine: ConcurrentEngine,
    id: String,
    request: Option<ProtocolRequest>,
    statements: Option<Vec<crate::query::LocatedStatement>>,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    shutdown: Option<Arc<AtomicBool>>,
    metrics_started: Instant,
}

struct OperationGuard {
    engine: ConcurrentEngine,
    id: String,
    finished: bool,
    metrics_started: Instant,
    request_id: String,
    protocol_version: u32,
}

pub(crate) struct StreamReadExecution {
    pub(crate) operation_id: String,
    pub(crate) request_id: String,
    pub(crate) version: u32,
    pub(crate) response: ProtocolResponse,
    control: ExecutionControl,
    terminal: OperationGuard,
    emission_started: Option<Instant>,
}

struct ProtocolObservationContext<'a> {
    request_id: Option<&'a str>,
    protocol_version: Option<u32>,
    operation: RequestOperation,
    elapsed: Duration,
    partial: bool,
    emission_micros: Option<u64>,
}

impl ConcurrentEngine {
    pub fn new(engine: Engine) -> Self {
        Self::build(engine, None).expect("default observer configuration is valid")
    }

    /// Construct an engine that emits value-free terminal and slow-query events.
    pub fn with_observer(
        engine: Engine,
        config: ObserverConfig,
        observer: Arc<dyn RequestObserver>,
    ) -> Result<Self, Error> {
        Self::build(engine, Some((config, observer)))
    }

    fn build(
        engine: Engine,
        observer: Option<(ObserverConfig, Arc<dyn RequestObserver>)>,
    ) -> Result<Self, Error> {
        let read_only = engine.is_read_only();
        let receipts = engine.idempotency_status().ok();
        let observer = observer
            .map(|(config, observer)| ObserverRegistry::new(config, observer))
            .transpose()?;
        Ok(Self {
            inner: Arc::new(ConcurrentEngineInner {
                retention_running: AtomicBool::new(false),
                read_only: AtomicBool::new(read_only),
                engine: Mutex::new(engine),
                read_slots: Mutex::new(0),
                read_ready: Condvar::new(),
                active_reads: AtomicUsize::new(0),
                queued_reads: AtomicUsize::new(0),
                active_writes: AtomicUsize::new(0),
                queued_writes: AtomicUsize::new(0),
                peak_active_reads: AtomicUsize::new(0),
                cancelled_operations: AtomicUsize::new(0),
                read_admissions: AtomicU64::new(0),
                read_queue_wait_micros: AtomicU64::new(0),
                max_read_queue_wait_micros: AtomicU64::new(0),
                write_admissions: AtomicU64::new(0),
                write_queue_wait_micros: AtomicU64::new(0),
                max_write_queue_wait_micros: AtomicU64::new(0),
                operations: Mutex::new(OperationRegistry::default()),
                metrics: MetricsRegistry::new(receipts.as_ref()),
                observer,
            }),
        })
    }

    pub fn register_read(
        &self,
        request: ProtocolRequest,
        deadline: Instant,
    ) -> Result<ReadOperation, Error> {
        self.register_read_with_shutdown(request, deadline, None)
    }

    pub fn register_read_with_shutdown(
        &self,
        request: ProtocolRequest,
        deadline: Instant,
        shutdown: Option<Arc<AtomicBool>>,
    ) -> Result<ReadOperation, Error> {
        let started = Instant::now();
        let request_id = request.request_id.clone();
        let version = request.version;
        let result = self.try_register_read_with_shutdown(request, deadline, shutdown, started);
        if let Err(error) = &result {
            self.inner.metrics.record(
                MetricOperation::Stream,
                started.elapsed(),
                Some(&error.code),
            );
            self.observe(EventInput {
                request_id: Some(&request_id),
                protocol_version: Some(version),
                operation: RequestOperation::StreamQuery,
                schema_revision: None,
                elapsed: started.elapsed(),
                execution: None,
                query_phases: None,
                analysis: None,
                mutation: None,
                returned_rows: 0,
                plan: None,
                error_code: Some(&error.code),
                storage_outcome_uncertain: false,
                partial: false,
                emission_micros: None,
            });
        }
        result
    }

    fn try_register_read_with_shutdown(
        &self,
        request: ProtocolRequest,
        deadline: Instant,
        shutdown: Option<Arc<AtomicBool>>,
        metrics_started: Instant,
    ) -> Result<ReadOperation, Error> {
        let statements = validate_read_operation(&request)?;
        let mut registry = self
            .inner
            .operations
            .lock()
            .map_err(|_| Error::new("E_INTERNAL", "operation registry lock poisoned"))?;
        registry.expire();
        if registry.active.len() >= MAX_READ_OPERATIONS {
            return Err(Error::new(
                "E_OPERATION_CAPACITY",
                format!("at most {MAX_READ_OPERATIONS} read operations may be registered"),
            ));
        }
        let id = (0..8)
            .find_map(|_| {
                let mut bytes = [0_u8; 16];
                getrandom::fill(&mut bytes).ok()?;
                let id = format!("o1.{}", URL_SAFE_NO_PAD.encode(bytes));
                (!registry.active.contains_key(&id)
                    && !registry.terminal.iter().any(|entry| entry.id == id))
                .then_some(id)
            })
            .ok_or_else(|| Error::new("E_INTERNAL", "cannot allocate operation capability"))?;
        let cancelled = Arc::new(AtomicBool::new(false));
        registry.active.insert(
            id.clone(),
            OperationEntry {
                phase: OperationPhase::Registered,
                cancelled: Arc::clone(&cancelled),
            },
        );
        Ok(ReadOperation {
            engine: self.clone(),
            id,
            request: Some(request),
            statements: Some(statements),
            deadline,
            cancelled,
            shutdown,
            metrics_started,
        })
    }

    pub fn cancel(&self, operation_id: &str) -> Result<CancelResult, Error> {
        self.cancel_with_context(operation_id, None, None)
    }

    pub(crate) fn cancel_protocol(
        &self,
        operation_id: &str,
        request_id: &str,
        protocol_version: u32,
    ) -> Result<CancelResult, Error> {
        self.cancel_with_context(operation_id, Some(request_id), Some(protocol_version))
    }

    fn cancel_with_context(
        &self,
        operation_id: &str,
        request_id: Option<&str>,
        protocol_version: Option<u32>,
    ) -> Result<CancelResult, Error> {
        let started = Instant::now();
        let result = self.try_cancel(operation_id);
        self.inner.metrics.record(
            MetricOperation::Stream,
            started.elapsed(),
            result.as_ref().err().map(|error| error.code.as_str()),
        );
        self.observe(EventInput {
            request_id,
            protocol_version,
            operation: RequestOperation::StreamCancel,
            schema_revision: None,
            elapsed: started.elapsed(),
            execution: None,
            query_phases: None,
            analysis: None,
            mutation: None,
            returned_rows: 0,
            plan: None,
            error_code: result.as_ref().err().map(|error| error.code.as_str()),
            storage_outcome_uncertain: false,
            partial: false,
            emission_micros: None,
        });
        result
    }

    fn try_cancel(&self, operation_id: &str) -> Result<CancelResult, Error> {
        validate_operation_id(operation_id)?;
        let mut registry = self
            .inner
            .operations
            .lock()
            .map_err(|_| Error::new("E_INTERNAL", "operation registry lock poisoned"))?;
        registry.expire();
        if let Some(entry) = registry.active.get_mut(operation_id) {
            if matches!(entry.phase, OperationPhase::Cancelling) {
                return Ok(CancelResult {
                    status: CancelStatus::Accepted,
                    outcome: None,
                });
            }
            entry.cancelled.store(true, Ordering::Release);
            entry.phase = OperationPhase::Cancelling;
            self.inner.read_ready.notify_all();
            return Ok(CancelResult {
                status: CancelStatus::Accepted,
                outcome: None,
            });
        }
        Ok(registry
            .terminal
            .iter()
            .find(|entry| entry.id == operation_id)
            .map_or(
                CancelResult {
                    status: CancelStatus::Unknown,
                    outcome: None,
                },
                |entry| CancelResult {
                    status: CancelStatus::AlreadyTerminal,
                    outcome: Some(entry.outcome),
                },
            ))
    }

    fn operation_phase(&self, id: &str, phase: OperationPhase) -> Result<(), Error> {
        let mut registry = self
            .inner
            .operations
            .lock()
            .map_err(|_| Error::new("E_INTERNAL", "operation registry lock poisoned"))?;
        let entry = registry
            .active
            .get_mut(id)
            .ok_or_else(|| Error::new("E_OPERATION_UNKNOWN", "read operation is not active"))?;
        if matches!(entry.phase, OperationPhase::Cancelling) {
            return Err(Error::new("E_CANCELLED", "read operation cancelled"));
        }
        entry.phase = phase;
        Ok(())
    }

    fn finish_operation(&self, id: &str, proposed: OperationOutcome) -> OperationOutcome {
        let mut registry = self
            .inner
            .operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = registry.active.remove(id) else {
            return proposed;
        };
        let outcome = {
            if matches!(entry.phase, OperationPhase::Cancelling) {
                OperationOutcome::Cancelled
            } else {
                proposed
            }
        };
        if outcome == OperationOutcome::Cancelled {
            self.inner
                .cancelled_operations
                .fetch_add(1, Ordering::Relaxed);
        }
        registry.terminal.push_back(OperationTombstone {
            id: id.to_owned(),
            outcome,
            completed: Instant::now(),
        });
        registry.expire();
        outcome
    }

    pub fn stats(&self) -> ConcurrencyStats {
        let registry = self
            .inner
            .operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ConcurrencyStats {
            active_reads: self.inner.active_reads.load(Ordering::Relaxed),
            queued_reads: self.inner.queued_reads.load(Ordering::Relaxed),
            active_writes: self.inner.active_writes.load(Ordering::Relaxed),
            queued_writes: self.inner.queued_writes.load(Ordering::Relaxed),
            peak_active_reads: self.inner.peak_active_reads.load(Ordering::Relaxed),
            max_active_reads: MAX_CONCURRENT_READS,
            registered_operations: registry.active.len(),
            queued_operations: registry
                .active
                .values()
                .filter(|entry| matches!(entry.phase, OperationPhase::Queued))
                .count(),
            executing_operations: registry
                .active
                .values()
                .filter(|entry| matches!(entry.phase, OperationPhase::Executing))
                .count(),
            emitting_operations: registry
                .active
                .values()
                .filter(|entry| matches!(entry.phase, OperationPhase::Emitting))
                .count(),
            cancelling_operations: registry
                .active
                .values()
                .filter(|entry| matches!(entry.phase, OperationPhase::Cancelling))
                .count(),
            cancelled_operations: self.inner.cancelled_operations.load(Ordering::Relaxed),
            max_read_operations: MAX_READ_OPERATIONS,
            read_admissions: self.inner.read_admissions.load(Ordering::Relaxed),
            read_queue_wait_micros: self.inner.read_queue_wait_micros.load(Ordering::Relaxed),
            max_read_queue_wait_micros: self
                .inner
                .max_read_queue_wait_micros
                .load(Ordering::Relaxed),
            write_admissions: self.inner.write_admissions.load(Ordering::Relaxed),
            write_queue_wait_micros: self.inner.write_queue_wait_micros.load(Ordering::Relaxed),
            max_write_queue_wait_micros: self
                .inner
                .max_write_queue_wait_micros
                .load(Ordering::Relaxed),
        }
    }

    /// Snapshot bounded, value-free metrics accumulated by this engine handle.
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.inner.metrics.snapshot(self.stats())
    }

    /// Return whether this execution boundary rejects mutating scripts.
    pub fn is_read_only(&self) -> bool {
        self.inner.read_only.load(Ordering::Acquire)
    }

    pub fn execute(&self, source: &str) -> QueryResponse {
        self.execute_until(source, Instant::now() + EXECUTION_TIMEOUT, None)
    }

    fn execute_until(
        &self,
        source: &str,
        deadline: Instant,
        shutdown: Option<&AtomicBool>,
    ) -> QueryResponse {
        let started = Instant::now();
        let operation = if source_is_read_only(source) {
            MetricOperation::Read
        } else {
            MetricOperation::Write
        };
        let response = if matches!(operation, MetricOperation::Read) {
            match self.with_read_snapshot(deadline, shutdown, |snapshot| {
                snapshot.execute_with_params_until(
                    source,
                    std::collections::BTreeMap::new(),
                    None,
                    deadline,
                )
            }) {
                Ok(response) => response,
                Err(error) => self.failure_with_schema(error),
            }
        } else {
            self.with_writer(|engine| {
                engine.execute_with_params_until(
                    source,
                    std::collections::BTreeMap::new(),
                    None,
                    deadline,
                )
            })
        };
        self.inner.metrics.record(
            operation,
            started.elapsed(),
            response.error.as_ref().map(|error| error.code.as_str()),
        );
        self.observe_query_response(
            None,
            None,
            request_operation(operation),
            started.elapsed(),
            &response,
            None,
        );
        response
    }

    pub fn execute_protocol_request(&self, request: ProtocolRequest) -> ProtocolResponse {
        self.execute_protocol_request_until(request, Instant::now() + EXECUTION_TIMEOUT)
    }

    pub fn execute_protocol_request_until(
        &self,
        request: ProtocolRequest,
        deadline: Instant,
    ) -> ProtocolResponse {
        self.execute_protocol_request_until_shutdown(request, deadline, None)
    }

    /// Run maintenance that needs exclusive mutable access to the Engine.
    /// Reads already holding snapshots continue on their captured commit;
    /// snapshot capture and other writes wait until this operation returns.
    pub fn with_exclusive<T>(&self, operation: impl FnOnce(&mut Engine) -> T) -> T {
        self.with_writer(operation)
    }

    /// Run an observed maintenance operation under exclusive engine access.
    pub fn with_maintenance<T>(
        &self,
        operation: impl FnOnce(&mut Engine) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let started = Instant::now();
        let (result, schema_revision, mutation, uncertain) = self.with_writer(|engine| {
            let result = operation(engine);
            (
                result,
                Some(engine.schema_info().revision),
                engine.last_mutation_profile(),
                engine.durable_outcome_uncertain(),
            )
        });
        self.inner.metrics.record(
            MetricOperation::Maintenance,
            started.elapsed(),
            result.as_ref().err().map(|_| "E_MAINTENANCE"),
        );
        let error_code = result.as_ref().err().map(|_| "E_MAINTENANCE");
        self.observe(EventInput {
            request_id: None,
            protocol_version: None,
            operation: RequestOperation::Maintenance,
            schema_revision,
            elapsed: started.elapsed(),
            execution: None,
            query_phases: None,
            analysis: None,
            mutation,
            returned_rows: 0,
            plan: None,
            error_code,
            storage_outcome_uncertain: uncertain,
            partial: false,
            emission_micros: None,
        });
        result
    }

    pub(crate) fn execute_protocol_request_until_shutdown(
        &self,
        request: ProtocolRequest,
        deadline: Instant,
        shutdown: Option<&AtomicBool>,
    ) -> ProtocolResponse {
        let started = Instant::now();
        let operation = metric_operation_for_request(&request);
        let request_id = request.request_id.clone();
        let protocol_version = request.version;
        let response = if protocol_request_is_read_only(&request) {
            let request_id = request.request_id.clone();
            let version = request.version;
            match self.with_read_snapshot(deadline, shutdown, |snapshot| {
                execute_protocol_request_until(snapshot, request, deadline)
            }) {
                Ok(response) => response,
                Err(error) => {
                    let mut response =
                        ProtocolResponse::failure(request_id, error, self.schema_info());
                    response.version = version;
                    response
                }
            }
        } else {
            self.with_writer(|engine| execute_protocol_request_until(engine, request, deadline))
        };
        self.inner.metrics.record(
            operation,
            started.elapsed(),
            response.error.as_ref().map(|error| error.code.as_str()),
        );
        self.observe_protocol_response(
            ProtocolObservationContext {
                request_id: Some(&request_id),
                protocol_version: Some(protocol_version),
                operation: request_operation(operation),
                elapsed: started.elapsed(),
                partial: false,
                emission_micros: None,
            },
            &response,
        );
        response
    }

    fn observe(&self, input: EventInput<'_>) {
        if let Some(observer) = &self.inner.observer {
            observer.record(input);
        }
    }

    fn observe_query_response(
        &self,
        request_id: Option<&str>,
        protocol_version: Option<u32>,
        operation: RequestOperation,
        elapsed: Duration,
        response: &QueryResponse,
        emission_micros: Option<u64>,
    ) {
        self.observe(EventInput {
            request_id,
            protocol_version,
            operation,
            schema_revision: response.schema.as_ref().map(|schema| schema.revision),
            elapsed,
            execution: response.execution,
            query_phases: response.execution_phases,
            analysis: response.analysis,
            mutation: None,
            returned_rows: response.execution_rows.unwrap_or(response.rows.len()),
            plan: response.execution_plan.clone(),
            error_code: response.error.as_ref().map(|error| error.code.as_str()),
            storage_outcome_uncertain: false,
            partial: false,
            emission_micros,
        });
    }

    fn observe_protocol_response(
        &self,
        context: ProtocolObservationContext<'_>,
        response: &ProtocolResponse,
    ) {
        self.observe(EventInput {
            request_id: context.request_id,
            protocol_version: context.protocol_version,
            operation: context.operation,
            schema_revision: response.schema.as_ref().map(|schema| schema.revision),
            elapsed: context.elapsed,
            execution: response.execution,
            query_phases: response.execution_phases,
            analysis: response.analysis,
            mutation: response.mutation_profile,
            returned_rows: response.execution_rows.unwrap_or(response.rows.len()),
            plan: response.execution_plan.clone(),
            error_code: response.error.as_ref().map(|error| error.code.as_str()),
            storage_outcome_uncertain: response.storage_outcome_uncertain,
            partial: context.partial,
            emission_micros: context.emission_micros,
        });
    }

    fn schema_info(&self) -> crate::SchemaInfo {
        self.inner
            .engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .schema_info()
    }

    fn failure_with_schema(&self, error: Error) -> QueryResponse {
        let mut response = QueryResponse::failure(error);
        response.schema = Some(self.schema_info());
        response
    }

    fn with_writer<T>(&self, execute: impl FnOnce(&mut Engine) -> T) -> T {
        let queued_at = Instant::now();
        self.inner.queued_writes.fetch_add(1, Ordering::AcqRel);
        let mut engine = self
            .inner
            .engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner.queued_writes.fetch_sub(1, Ordering::AcqRel);
        record_wait(
            &self.inner.write_admissions,
            &self.inner.write_queue_wait_micros,
            &self.inner.max_write_queue_wait_micros,
            queued_at.elapsed(),
        );
        self.inner.active_writes.fetch_add(1, Ordering::AcqRel);
        struct ActiveWrite<'a>(&'a AtomicUsize);
        impl Drop for ActiveWrite<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _active = ActiveWrite(&self.inner.active_writes);
        let result = execute(&mut engine);
        self.inner
            .read_only
            .store(engine.is_read_only(), Ordering::Release);
        if engine.idempotency_receipt_count() != self.inner.metrics.receipt_count() {
            let receipts = engine.idempotency_status().ok();
            self.inner.metrics.update_receipts(receipts.as_ref());
        }
        result
    }

    fn with_read_snapshot<T>(
        &self,
        deadline: Instant,
        shutdown: Option<&AtomicBool>,
        execute: impl FnOnce(&mut Engine) -> T,
    ) -> Result<T, Error> {
        let mut permit = self.acquire_read(deadline, shutdown)?;
        let mut snapshot = self
            .inner
            .engine
            .lock()
            .map_err(|_| Error::new("E_INTERNAL", "engine lock poisoned"))?
            .read_snapshot();
        permit.start();
        let result = execute(&mut snapshot);
        drop(permit);
        Ok(result)
    }

    fn acquire_read(
        &self,
        deadline: Instant,
        shutdown: Option<&AtomicBool>,
    ) -> Result<ReadPermit<'_>, Error> {
        let queued_at = Instant::now();
        self.inner.queued_reads.fetch_add(1, Ordering::AcqRel);
        if shutdown.is_some_and(|signal| signal.load(Ordering::Acquire)) {
            self.inner.queued_reads.fetch_sub(1, Ordering::AcqRel);
            return Err(Error::new("E_SHUTDOWN", "server is shutting down"));
        }
        let mut active = self
            .inner
            .read_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active >= MAX_CONCURRENT_READS {
            if shutdown.is_some_and(|signal| signal.load(Ordering::Acquire)) {
                self.inner.queued_reads.fetch_sub(1, Ordering::AcqRel);
                return Err(Error::new("E_SHUTDOWN", "server is shutting down"));
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                self.inner.queued_reads.fetch_sub(1, Ordering::AcqRel);
                return Err(Error::new(
                    "E_TIMEOUT",
                    "request deadline expired while waiting for a read snapshot",
                ));
            };
            let wait = remaining.min(CONNECTION_POLL);
            let (next, _) = self
                .inner
                .read_ready
                .wait_timeout(active, wait)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active = next;
        }
        *active += 1;
        record_wait(
            &self.inner.read_admissions,
            &self.inner.read_queue_wait_micros,
            &self.inner.max_read_queue_wait_micros,
            queued_at.elapsed(),
        );
        Ok(ReadPermit {
            owner: self,
            started: false,
        })
    }

    fn with_controlled_read_snapshot<T>(
        &self,
        operation_id: &str,
        control: &ExecutionControl,
        execute: impl FnOnce(&mut Engine) -> T,
    ) -> Result<T, Error> {
        let mut permit = self.acquire_controlled_read(control)?;
        self.operation_phase(operation_id, OperationPhase::Executing)?;
        let mut snapshot = self
            .inner
            .engine
            .lock()
            .map_err(|_| Error::new("E_INTERNAL", "engine lock poisoned"))?
            .read_snapshot();
        permit.start();
        control.checkpoint()?;
        let result = execute(&mut snapshot);
        drop(permit);
        Ok(result)
    }

    fn acquire_controlled_read(&self, control: &ExecutionControl) -> Result<ReadPermit<'_>, Error> {
        let queued_at = Instant::now();
        self.inner.queued_reads.fetch_add(1, Ordering::AcqRel);
        let mut active = self
            .inner
            .read_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active >= MAX_CONCURRENT_READS {
            if let Err(error) = control.checkpoint() {
                self.inner.queued_reads.fetch_sub(1, Ordering::AcqRel);
                return Err(error);
            }
            let Some(remaining) = control.remaining() else {
                self.inner.queued_reads.fetch_sub(1, Ordering::AcqRel);
                return Err(Error::new(
                    "E_TIMEOUT",
                    "request execution deadline exceeded",
                ));
            };
            let (next, _) = self
                .inner
                .read_ready
                .wait_timeout(active, remaining.min(CONNECTION_POLL))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active = next;
        }
        if let Err(error) = control.checkpoint() {
            self.inner.queued_reads.fetch_sub(1, Ordering::AcqRel);
            return Err(error);
        }
        *active += 1;
        record_wait(
            &self.inner.read_admissions,
            &self.inner.read_queue_wait_micros,
            &self.inner.max_read_queue_wait_micros,
            queued_at.elapsed(),
        );
        Ok(ReadPermit {
            owner: self,
            started: false,
        })
    }
}

fn record_wait(admissions: &AtomicU64, total: &AtomicU64, maximum: &AtomicU64, elapsed: Duration) {
    let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    saturating_add(admissions, 1);
    saturating_add(total, micros);
    maximum.fetch_max(micros, Ordering::Relaxed);
}

fn saturating_add(counter: &AtomicU64, amount: u64) {
    let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
        Some(current.saturating_add(amount))
    });
}

impl OperationRegistry {
    fn expire(&mut self) {
        let cutoff = Instant::now()
            .checked_sub(OPERATION_TOMBSTONE_TTL)
            .unwrap_or_else(Instant::now);
        while self
            .terminal
            .front()
            .is_some_and(|entry| entry.completed <= cutoff)
            || self.terminal.len() > MAX_OPERATION_TOMBSTONES
        {
            self.terminal.pop_front();
        }
    }
}

impl ReadOperation {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn stream_control(&self) -> ExecutionControl {
        ExecutionControl::cancellable(
            self.deadline,
            Arc::clone(&self.cancelled),
            self.shutdown.clone(),
        )
    }

    pub(crate) fn request_id(&self) -> &str {
        self.request
            .as_ref()
            .map(|request| request.request_id.as_str())
            .expect("registered read has a request")
    }

    pub(crate) fn version(&self) -> u32 {
        self.request
            .as_ref()
            .map(|request| request.version)
            .expect("registered read has a request")
    }

    pub fn start(self) -> ProtocolResponse {
        self.execute_registered().finish_response()
    }

    pub(crate) fn start_stream(self, sink: &mut dyn QueryRowSink) -> StreamReadExecution {
        self.execute_stream_registered(sink)
    }

    fn execute_registered(mut self) -> StreamReadExecution {
        let request = self.request.take().expect("read operation starts once");
        let statements = self
            .statements
            .take()
            .expect("registered read owns its parsed statement");
        let terminal = OperationGuard {
            engine: self.engine.clone(),
            id: self.id.clone(),
            finished: false,
            metrics_started: self.metrics_started,
            request_id: request.request_id.clone(),
            protocol_version: request.version,
        };
        let request_id = request.request_id.clone();
        let version = request.version;
        let control = ExecutionControl::cancellable(
            self.deadline,
            Arc::clone(&self.cancelled),
            self.shutdown.clone(),
        );
        let result = self
            .engine
            .operation_phase(&self.id, OperationPhase::Queued)
            .and_then(|()| request.decode_params())
            .and_then(|parameters| {
                self.engine
                    .with_controlled_read_snapshot(&self.id, &control, |snapshot| {
                        snapshot.execute_read_statements_controlled(
                            statements,
                            parameters,
                            request.schema.as_ref(),
                            &control,
                        )
                    })
            });
        let mut response = match result {
            Ok(response) => ProtocolResponse::from_query(request_id, response),
            Err(error) => ProtocolResponse::failure(request_id, error, self.engine.schema_info()),
        };
        response.version = version;
        StreamReadExecution {
            operation_id: self.id.clone(),
            request_id: request.request_id,
            version,
            response,
            control,
            terminal,
            emission_started: None,
        }
    }

    fn execute_stream_registered(mut self, sink: &mut dyn QueryRowSink) -> StreamReadExecution {
        let request = self.request.take().expect("read operation starts once");
        let statements = self
            .statements
            .take()
            .expect("registered read owns its parsed statement");
        let terminal = OperationGuard {
            engine: self.engine.clone(),
            id: self.id.clone(),
            finished: false,
            metrics_started: self.metrics_started,
            request_id: request.request_id.clone(),
            protocol_version: request.version,
        };
        let request_id = request.request_id.clone();
        let version = request.version;
        let control = ExecutionControl::cancellable(
            self.deadline,
            Arc::clone(&self.cancelled),
            self.shutdown.clone(),
        );
        let mut emission_started = None;
        let result = self
            .engine
            .operation_phase(&self.id, OperationPhase::Queued)
            .and_then(|()| request.decode_params())
            .and_then(|parameters| {
                self.engine
                    .with_controlled_read_snapshot(&self.id, &control, |snapshot| {
                        self.engine
                            .operation_phase(&self.id, OperationPhase::Emitting)?;
                        emission_started = Some(Instant::now());
                        snapshot.execute_read_stream_controlled(
                            statements,
                            parameters,
                            request.schema.as_ref(),
                            &control,
                            sink,
                        )
                    })
            })
            .and_then(|response| response);
        let mut response = match result {
            Ok(response) => ProtocolResponse::from_query(request_id, response),
            Err(error) => ProtocolResponse::failure(request_id, error, self.engine.schema_info()),
        };
        response.version = version;
        StreamReadExecution {
            operation_id: self.id.clone(),
            request_id: request.request_id,
            version,
            response,
            control,
            terminal,
            emission_started,
        }
    }
}

impl StreamReadExecution {
    fn proposed_outcome(&self) -> OperationOutcome {
        if self.response.ok {
            OperationOutcome::Completed
        } else if self
            .response
            .error
            .as_ref()
            .is_some_and(|error| error.code == "E_CANCELLED")
        {
            OperationOutcome::Cancelled
        } else {
            OperationOutcome::Failed
        }
    }

    fn finish_response(mut self) -> ProtocolResponse {
        let proposed = self.proposed_outcome();
        let outcome = self.terminal.finish(proposed);
        if outcome == OperationOutcome::Cancelled
            && self
                .response
                .error
                .as_ref()
                .is_none_or(|error| error.code != "E_CANCELLED")
        {
            self.response = ProtocolResponse::failure(
                self.response.request_id,
                Error::new("E_CANCELLED", "read operation cancelled"),
                self.response
                    .schema
                    .unwrap_or_else(|| self.terminal.engine.schema_info()),
            );
            self.response.version = self.version;
        }
        self.terminal.engine.inner.metrics.record(
            MetricOperation::Stream,
            self.terminal.metrics_started.elapsed(),
            self.response
                .error
                .as_ref()
                .map(|error| error.code.as_str()),
        );
        self.terminal.engine.observe_protocol_response(
            ProtocolObservationContext {
                request_id: Some(&self.request_id),
                protocol_version: Some(self.version),
                operation: RequestOperation::StreamQuery,
                elapsed: self.terminal.metrics_started.elapsed(),
                partial: self.response.error.is_some()
                    && self.response.execution_rows.unwrap_or(0) > 0,
                emission_micros: None,
            },
            &self.response,
        );
        self.response
    }

    pub(crate) fn checkpoint(&self) -> Result<(), Error> {
        self.control.checkpoint()
    }

    pub(crate) fn finish(
        &mut self,
        outcome: OperationOutcome,
        error_code: Option<&str>,
    ) -> OperationOutcome {
        let outcome = self.terminal.finish(outcome);
        let effective_error = match outcome {
            OperationOutcome::Completed => None,
            OperationOutcome::Cancelled => Some("E_CANCELLED"),
            OperationOutcome::Failed => Some(error_code.unwrap_or("E_INTERNAL")),
        };
        self.terminal.engine.inner.metrics.record(
            MetricOperation::Stream,
            self.terminal.metrics_started.elapsed(),
            effective_error,
        );
        let elapsed = self.terminal.metrics_started.elapsed();
        self.terminal.engine.observe(EventInput {
            request_id: Some(&self.request_id),
            protocol_version: Some(self.version),
            operation: RequestOperation::StreamQuery,
            schema_revision: self.response.schema.as_ref().map(|schema| schema.revision),
            elapsed,
            execution: self.response.execution,
            query_phases: self.response.execution_phases,
            analysis: self.response.analysis,
            mutation: None,
            returned_rows: self.response.execution_rows.unwrap_or(0),
            plan: self.response.execution_plan.clone(),
            error_code: effective_error,
            storage_outcome_uncertain: false,
            partial: effective_error.is_some() && self.response.execution_rows.unwrap_or(0) > 0,
            emission_micros: self
                .emission_started
                .map(|started| duration_micros(started.elapsed())),
        });
        outcome
    }

    pub(crate) fn cancel_local(&self) {
        let _ = self.terminal.engine.cancel(&self.operation_id);
    }
}

impl OperationGuard {
    fn finish(&mut self, outcome: OperationOutcome) -> OperationOutcome {
        let outcome = self.engine.finish_operation(&self.id, outcome);
        self.finished = true;
        outcome
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if !self.finished {
            let outcome = self
                .engine
                .finish_operation(&self.id, OperationOutcome::Failed);
            let error_code = match outcome {
                OperationOutcome::Cancelled => "E_CANCELLED",
                OperationOutcome::Failed => "E_OPERATION_DROPPED",
                OperationOutcome::Completed => return,
            };
            self.engine.inner.metrics.record(
                MetricOperation::Stream,
                self.metrics_started.elapsed(),
                Some(error_code),
            );
            self.engine.observe(EventInput {
                request_id: Some(&self.request_id),
                protocol_version: Some(self.protocol_version),
                operation: RequestOperation::StreamQuery,
                schema_revision: None,
                elapsed: self.metrics_started.elapsed(),
                execution: None,
                query_phases: None,
                analysis: None,
                mutation: None,
                returned_rows: 0,
                plan: None,
                error_code: Some(error_code),
                storage_outcome_uncertain: false,
                partial: false,
                emission_micros: None,
            });
        }
    }
}

impl Drop for ReadOperation {
    fn drop(&mut self) {
        if let Some(request) = &self.request {
            let mut registry = self
                .engine
                .inner
                .operations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry.active.remove(&self.id);
            drop(registry);
            self.engine.inner.metrics.record(
                MetricOperation::Stream,
                self.metrics_started.elapsed(),
                Some("E_OPERATION_DROPPED"),
            );
            self.engine.observe(EventInput {
                request_id: Some(&request.request_id),
                protocol_version: Some(request.version),
                operation: RequestOperation::StreamQuery,
                schema_revision: None,
                elapsed: self.metrics_started.elapsed(),
                execution: None,
                query_phases: None,
                analysis: None,
                mutation: None,
                returned_rows: 0,
                plan: None,
                error_code: Some("E_OPERATION_DROPPED"),
                storage_outcome_uncertain: false,
                partial: false,
                emission_micros: None,
            });
        }
    }
}

fn validate_operation_id(id: &str) -> Result<(), Error> {
    let Some(encoded) = id.strip_prefix("o1.") else {
        return Err(Error::new("E_OPERATION_ID", "invalid operation capability"));
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| Error::new("E_OPERATION_ID", "invalid operation capability"))?;
    if bytes.len() != 16 || URL_SAFE_NO_PAD.encode(&bytes) != encoded {
        return Err(Error::new("E_OPERATION_ID", "invalid operation capability"));
    }
    Ok(())
}

fn validate_read_operation(
    request: &ProtocolRequest,
) -> Result<Vec<crate::query::LocatedStatement>, Error> {
    if !supported_version(request.version) {
        return Err(Error::new(
            "E_PROTOCOL_VERSION",
            "supported protocol versions are 1 and 2",
        ));
    }
    if request.request_id.len() > MAX_REQUEST_ID_BYTES {
        return Err(Error::new("E_LIMIT", "request_id exceeds byte limit"));
    }
    if request.introspect.is_some()
        || request.receipts.is_some()
        || request.idempotency_key.is_some()
        || request.page.is_some()
    {
        return Err(Error::new(
            "E_STREAM_SHAPE",
            "streaming accepts only a query, params, and schema precondition",
        ));
    }
    let statements = crate::syntax::parse(&request.query)?;
    if statements.len() != 1
        || !matches!(
            statements[0].statement,
            crate::query::Statement::Pipeline(_)
        )
    {
        return Err(Error::new(
            "E_STREAM_SHAPE",
            "streaming requires exactly one read query",
        ));
    }
    Ok(statements)
}

struct ReadPermit<'a> {
    owner: &'a ConcurrentEngine,
    started: bool,
}

impl ReadPermit<'_> {
    fn start(&mut self) {
        debug_assert!(!self.started);
        self.started = true;
        self.owner.inner.queued_reads.fetch_sub(1, Ordering::AcqRel);
        let current = self.owner.inner.active_reads.fetch_add(1, Ordering::AcqRel) + 1;
        self.owner
            .inner
            .peak_active_reads
            .fetch_max(current, Ordering::AcqRel);
    }
}

impl Drop for ReadPermit<'_> {
    fn drop(&mut self) {
        let mut active = self
            .owner
            .inner
            .read_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active -= 1;
        if self.started {
            self.owner.inner.active_reads.fetch_sub(1, Ordering::AcqRel);
        } else {
            self.owner.inner.queued_reads.fetch_sub(1, Ordering::AcqRel);
        }
        self.owner.inner.read_ready.notify_one();
    }
}

fn source_is_read_only(source: &str) -> bool {
    crate::syntax::parse(source).map_or(true, |statements| {
        statements
            .iter()
            .all(|located| !located.statement.is_mutating())
    })
}

fn protocol_request_is_read_only(request: &ProtocolRequest) -> bool {
    match request.receipts.as_ref() {
        Some(ReceiptOperation::Prune { confirm: true, .. }) => false,
        Some(ReceiptOperation::Status | ReceiptOperation::Prune { .. }) => true,
        None if request.introspect.is_some() => true,
        None => source_is_read_only(&request.query),
    }
}

fn metric_operation_for_request(request: &ProtocolRequest) -> MetricOperation {
    if request.receipts.is_some() {
        MetricOperation::Receipt
    } else if request.introspect.is_some() {
        MetricOperation::Introspection
    } else if protocol_request_is_read_only(request) {
        MetricOperation::Read
    } else {
        MetricOperation::Write
    }
}

fn request_operation(operation: MetricOperation) -> RequestOperation {
    match operation {
        MetricOperation::Read => RequestOperation::Read,
        MetricOperation::Write => RequestOperation::Write,
        MetricOperation::Introspection => RequestOperation::Introspection,
        MetricOperation::Receipt => RequestOperation::Receipt,
        MetricOperation::Stream => RequestOperation::StreamQuery,
        MetricOperation::Maintenance => RequestOperation::Maintenance,
    }
}

#[derive(Default)]
struct RuntimeStats {
    active: AtomicUsize,
    accepted: AtomicUsize,
    rejected: AtomicUsize,
    requests: AtomicUsize,
    failed: AtomicUsize,
}

impl RuntimeStats {
    fn snapshot(&self, concurrency: ConcurrencyStats) -> ServerStats {
        ServerStats {
            accepted_connections: self.accepted.load(Ordering::Relaxed),
            rejected_connections: self.rejected.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            failed_requests: self.failed.load(Ordering::Relaxed),
            concurrency,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRequest {
    query: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum OutgoingResponse {
    Legacy(Box<QueryResponse>),
    Versioned(Box<ProtocolResponse>),
}

impl OutgoingResponse {
    fn ok(&self) -> bool {
        match self {
            Self::Legacy(response) => response.ok,
            Self::Versioned(response) => response.ok,
        }
    }

    fn limit_fallback(&self) -> serde_json::Value {
        let error = Error::new(
            "E_LIMIT",
            format!("response exceeds {MAX_RESPONSE_BYTES} byte limit"),
        );
        match self {
            Self::Legacy(_) => serde_json::to_value(QueryResponse::failure(error))
                .expect("limit response serialization cannot fail"),
            Self::Versioned(response) => serde_json::json!({
                "version": response.version,
                "request_id": response.request_id,
                "ok": false,
                "message": error.to_string(),
                "columns": [],
                "rows": [],
                "error": error,
                "schema": response.schema,
            }),
        }
    }
}

pub fn run_server(
    addr: &str,
    wal_path: Option<PathBuf>,
    snapshot_path: Option<PathBuf>,
    snapshot_every: usize,
) -> Result<(), String> {
    run_server_with_db(addr, None, wal_path, snapshot_path, snapshot_every)
}

pub fn run_server_with_db(
    addr: &str,
    db_path: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    snapshot_path: Option<PathBuf>,
    snapshot_every: usize,
) -> Result<(), String> {
    run_server_with_db_read_only(
        addr,
        db_path,
        wal_path,
        snapshot_path,
        snapshot_every,
        false,
    )
}

pub fn run_server_with_db_read_only(
    addr: &str,
    db_path: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    snapshot_path: Option<PathBuf>,
    snapshot_every: usize,
    read_only: bool,
) -> Result<(), String> {
    run_server_with_receipt_retention(
        addr,
        db_path,
        wal_path,
        snapshot_path,
        snapshot_every,
        read_only,
        None,
    )
}

pub fn run_server_with_receipt_retention(
    addr: &str,
    db_path: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    snapshot_path: Option<PathBuf>,
    snapshot_every: usize,
    read_only: bool,
    retention: Option<ReceiptRetentionSchedule>,
) -> Result<(), String> {
    run_server_with_options(ServerOptions {
        addr: addr.to_owned(),
        db_path,
        db_dir: None,
        tokens_file: None,
        tokens_env: None,
        admin_token_env: None,
        idle_close_secs: DEFAULT_IDLE_CLOSE_SECS,
        redb_cache_mb: None,
        wal_path,
        snapshot_path,
        snapshot_every,
        read_only,
        retention,
        http: None,
    })
}

#[cfg(feature = "http")]
struct ValidatedHttpOptions {
    addrs: Vec<std::net::SocketAddr>,
    no_tcp: bool,
    config: crate::asynchronous::http::Config,
    bearer_auth: Option<crate::asynchronous::http::BearerAuth>,
    worker_threads: Option<usize>,
}

#[cfg(feature = "http")]
fn build_http_runtime(worker_threads: Option<usize>) -> Result<tokio::runtime::Runtime, String> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Some(threads) = worker_threads {
        builder.worker_threads(threads);
    }
    builder
        .build()
        .map_err(|error| format!("start HTTP runtime: {error}"))
}

#[cfg(feature = "http")]
fn validate_http_options(
    options: &HttpServerOptions,
    require_single_bearer_for_non_loopback: bool,
) -> Result<ValidatedHttpOptions, String> {
    use std::net::ToSocketAddrs;

    if !(1..=MAX_HTTP_REQUEST_TIMEOUT_MS).contains(&options.request_timeout_ms) {
        return Err(format!(
            "E_CONFIG: --http-request-timeout-ms must be between 1 and {MAX_HTTP_REQUEST_TIMEOUT_MS}"
        ));
    }
    if options.worker_threads == Some(0) {
        return Err("E_CONFIG: --worker-threads must be at least 1".into());
    }
    let bearer_auth = match &options.auth_token_env {
        Some(env_name) => {
            if env_name.trim().is_empty() {
                return Err(
                    "E_CONFIG: --http-auth-token-env must name a non-empty environment variable"
                        .into(),
                );
            }
            let token = match std::env::var(env_name) {
                Ok(value) if !value.is_empty() => value,
                Ok(_) => {
                    return Err(format!(
                        "E_CONFIG: HTTP auth token environment variable '{env_name}' is empty"
                    ));
                }
                Err(std::env::VarError::NotPresent) => {
                    return Err(format!(
                        "E_CONFIG: HTTP auth token environment variable '{env_name}' is not set"
                    ));
                }
                Err(std::env::VarError::NotUnicode(_)) => {
                    return Err(format!(
                        "E_CONFIG: HTTP auth token environment variable '{env_name}' must be valid UTF-8"
                    ));
                }
            };
            Some(
                crate::asynchronous::http::BearerAuth::new(&token)
                    .map_err(|error| error.to_string())?,
            )
        }
        None => None,
    };
    let addrs: Vec<std::net::SocketAddr> = options
        .addr
        .to_socket_addrs()
        .map_err(|error| format!("E_CONFIG: invalid --http-addr '{}': {error}", options.addr))?
        .collect();
    if addrs.is_empty() {
        return Err(format!(
            "E_CONFIG: --http-addr '{}' did not resolve to any socket address",
            options.addr
        ));
    }
    if require_single_bearer_for_non_loopback
        && bearer_auth.is_none()
        && addrs.iter().any(|addr| !addr.ip().is_loopback())
    {
        return Err("E_CONFIG: non-loopback --http-addr requires --http-auth-token-env".into());
    }
    Ok(ValidatedHttpOptions {
        addrs,
        no_tcp: options.no_tcp,
        config: crate::asynchronous::http::Config {
            request_timeout: Duration::from_millis(options.request_timeout_ms),
        },
        bearer_auth,
        worker_threads: options.worker_threads,
    })
}

#[cfg(feature = "http")]
fn load_token_router(
    tokens_file: Option<&std::path::Path>,
    tokens_env: Option<&str>,
) -> Result<crate::asynchronous::multi_db::TokenRouter, String> {
    match (tokens_file, tokens_env) {
        (Some(path), None) => {
            let contents = std::fs::read_to_string(path).map_err(|error| {
                format!("E_CONFIG: read --tokens-file '{}': {error}", path.display())
            })?;
            crate::asynchronous::multi_db::TokenRouter::parse_lines(&contents)
                .map_err(|error| error.to_string())
        }
        (None, Some(env_name)) => {
            if env_name.trim().is_empty() {
                return Err(
                    "E_CONFIG: --tokens-env must name a non-empty environment variable".into(),
                );
            }
            let value = match std::env::var(env_name) {
                Ok(value) if !value.trim().is_empty() => value,
                Ok(_) => {
                    return Err(format!(
                        "E_CONFIG: multi-DB tokens environment variable '{env_name}' is empty"
                    ));
                }
                Err(std::env::VarError::NotPresent) => {
                    return Err(format!(
                        "E_CONFIG: multi-DB tokens environment variable '{env_name}' is not set"
                    ));
                }
                Err(std::env::VarError::NotUnicode(_)) => {
                    return Err(format!(
                        "E_CONFIG: multi-DB tokens environment variable '{env_name}' must be valid UTF-8"
                    ));
                }
            };
            crate::asynchronous::multi_db::TokenRouter::parse_env_value(&value)
                .map_err(|error| error.to_string())
        }
        (Some(_), Some(_)) => {
            Err("E_CONFIG: specify only one of --tokens-file or --tokens-env".into())
        }
        (None, None) => {
            Err("E_CONFIG: --db-dir requires either --tokens-file or --tokens-env".into())
        }
    }
}

#[cfg(feature = "http")]
fn serve_http_until(
    std_listener: TcpListener,
    engine: ConcurrentEngine,
    config: crate::asynchronous::http::Config,
    bearer_auth: Option<crate::asynchronous::http::BearerAuth>,
    worker_threads: Option<usize>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    std_listener
        .set_nonblocking(true)
        .map_err(|error| format!("set HTTP listener nonblocking: {error}"))?;
    let runtime = build_http_runtime(worker_threads)?;
    let app = crate::asynchronous::http::router_with_options(
        engine,
        config,
        bearer_auth,
        Some(Arc::clone(&shutdown)),
    );
    let drain_timeout = config.request_timeout + Duration::from_secs(1);
    let result = runtime.block_on(async move {
        use std::future::IntoFuture;

        let listener = tokio::net::TcpListener::from_std(std_listener)
            .map_err(|error| format!("adopt HTTP listener: {error}"))?;
        let shutdown_signal = Arc::clone(&shutdown);
        let serve_future = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !shutdown_signal.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .into_future();
        tokio::pin!(serve_future);
        tokio::select! {
            result = &mut serve_future => result.map_err(|error| format!("serve HTTP: {error}")),
            () = async {
                while !shutdown.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                tokio::time::sleep(drain_timeout).await;
            } => Ok(()),
        }
    });
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

#[cfg(feature = "http")]
fn load_admin_bearer_auth(
    admin_token_env: Option<&str>,
) -> Result<Option<crate::asynchronous::http::BearerAuth>, String> {
    let Some(env_name) = admin_token_env else {
        return Ok(None);
    };
    if env_name.trim().is_empty() {
        return Err(
            "E_CONFIG: --admin-token-env must name a non-empty environment variable".into(),
        );
    }
    let value = match std::env::var(env_name) {
        Ok(value) if !value.trim().is_empty() => value,
        Ok(_) => {
            return Err(format!(
                "E_CONFIG: multi-DB admin token environment variable '{env_name}' is empty"
            ));
        }
        Err(std::env::VarError::NotPresent) => {
            return Err(format!(
                "E_CONFIG: multi-DB admin token environment variable '{env_name}' is not set"
            ));
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(format!(
                "E_CONFIG: multi-DB admin token environment variable '{env_name}' must be valid UTF-8"
            ));
        }
    };
    crate::asynchronous::http::BearerAuth::new(value.trim())
        .map(Some)
        .map_err(|error| error.to_string())
}

#[cfg(feature = "http")]
fn serve_multi_db_http_until(
    std_listener: TcpListener,
    pool: crate::asynchronous::multi_db::MultiDbPool,
    config: crate::asynchronous::http::Config,
    token_router: crate::asynchronous::multi_db::TokenRouter,
    admin_auth: Option<crate::asynchronous::http::BearerAuth>,
    worker_threads: Option<usize>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    std_listener
        .set_nonblocking(true)
        .map_err(|error| format!("set HTTP listener nonblocking: {error}"))?;
    let runtime = build_http_runtime(worker_threads)?;
    let app = crate::asynchronous::multi_db::router_with_admin(
        pool.clone(),
        config,
        token_router,
        admin_auth,
        Some(Arc::clone(&shutdown)),
    );
    let drain_timeout = config.request_timeout + Duration::from_secs(1);
    let result = runtime.block_on(async move {
        use std::future::IntoFuture;

        let reaper = pool.spawn_reaper(Arc::clone(&shutdown));
        let listener = tokio::net::TcpListener::from_std(std_listener)
            .map_err(|error| format!("adopt HTTP listener: {error}"))?;
        let shutdown_signal = Arc::clone(&shutdown);
        let serve_future = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !shutdown_signal.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .into_future();
        tokio::pin!(serve_future);
        let serve_result = tokio::select! {
            result = &mut serve_future => result.map_err(|error| format!("serve HTTP: {error}")),
            () = async {
                while !shutdown.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                tokio::time::sleep(drain_timeout).await;
            } => Ok(()),
        };
        shutdown.store(true, Ordering::Release);
        if let Some(handle) = reaper {
            handle.abort();
            let _ = handle.await;
        }
        serve_result
    });
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

pub fn run_server_with_options(options: ServerOptions) -> Result<(), String> {
    let ServerOptions {
        addr,
        db_path,
        db_dir,
        tokens_file,
        tokens_env,
        admin_token_env,
        idle_close_secs,
        redb_cache_mb,
        wal_path,
        snapshot_path,
        snapshot_every,
        read_only,
        retention,
        http,
    } = options;

    if let Some(mb) = redb_cache_mb
        && !(1..=MAX_REDB_CACHE_MB).contains(&mb)
    {
        return Err(format!(
            "E_CONFIG: --redb-cache-mb must be between 1 and {MAX_REDB_CACHE_MB}"
        ));
    }

    if let Some(db_dir) = db_dir {
        if db_path.is_some()
            || wal_path.is_some()
            || snapshot_path.is_some()
            || snapshot_every > 0
            || retention.is_some()
        {
            return Err(
                "E_CONFIG: --db-dir cannot be combined with --db, WAL/snapshot, or receipt retention options"
                    .into(),
            );
        }
        #[cfg(not(feature = "http"))]
        {
            let _ = (
                db_dir,
                tokens_file,
                tokens_env,
                admin_token_env,
                idle_close_secs,
                read_only,
                http,
            );
            return Err("E_CONFIG: --db-dir requires building unionid with --features http".into());
        }
        #[cfg(feature = "http")]
        {
            let http = http
                .ok_or_else(|| "E_CONFIG: --db-dir requires --http-addr and --no-tcp".to_owned())?;
            if !http.no_tcp {
                return Err("E_CONFIG: --db-dir requires --no-tcp".into());
            }
            if http.auth_token_env.is_some() {
                return Err(
                    "E_CONFIG: --db-dir cannot be combined with --http-auth-token-env; use --tokens-file or --tokens-env"
                        .into(),
                );
            }
            let validated = validate_http_options(&http, false)?;
            let token_router = load_token_router(tokens_file.as_deref(), tokens_env.as_deref())?;
            let admin_auth = load_admin_bearer_auth(admin_token_env.as_deref())?;
            if read_only {
                if !db_dir.is_dir() {
                    return Err(format!(
                        "E_CONFIG: read-only --db-dir '{}' does not exist or is not a directory",
                        db_dir.display()
                    ));
                }
            } else if db_dir.exists() {
                if !db_dir.is_dir() {
                    return Err(format!(
                        "E_CONFIG: --db-dir '{}' is not a directory",
                        db_dir.display()
                    ));
                }
            } else {
                std::fs::create_dir_all(&db_dir).map_err(|error| {
                    format!("E_IO: create --db-dir '{}': {error}", db_dir.display())
                })?;
            }
            let cache_mb = redb_cache_mb.unwrap_or(DEFAULT_MULTI_DB_REDB_CACHE_MB);
            let pool = crate::asynchronous::multi_db::MultiDbPool::new(
                crate::asynchronous::multi_db::MultiDbConfig {
                    db_dir,
                    read_only,
                    idle_close: (idle_close_secs > 0).then(|| Duration::from_secs(idle_close_secs)),
                    redb_cache_bytes: cache_mb * 1024 * 1024,
                },
                &token_router.db_names(),
            )
            .map_err(|error| error.to_string())?;
            let listener = TcpListener::bind(validated.addrs.as_slice())
                .map_err(|e| format!("bind HTTP {}: {e}", http.addr))?;
            println!(
                "unionid HTTP server listening on http://{}",
                listener.local_addr().map_err(|e| e.to_string())?
            );
            std::io::stdout().flush().map_err(|e| e.to_string())?;

            let shutdown = Arc::new(AtomicBool::new(false));
            let signal = Arc::clone(&shutdown);
            ctrlc::set_handler(move || signal.store(true, Ordering::Release))
                .map_err(|error| format!("install shutdown handler: {error}"))?;

            let result = serve_multi_db_http_until(
                listener,
                pool.clone(),
                validated.config,
                token_router,
                admin_auth,
                validated.worker_threads,
                shutdown,
            );
            let final_stats = pool.stats();
            drop(pool);
            result?;
            eprintln!(
                "unionid multi-DB HTTP server stopped: configured_dbs={}, open_dbs_at_shutdown={}",
                final_stats.configured_dbs, final_stats.open_dbs
            );
            return Ok(());
        }
    }

    if tokens_file.is_some() || tokens_env.is_some() || admin_token_env.is_some() {
        return Err(
            "E_CONFIG: --tokens-file, --tokens-env, and --admin-token-env require --db-dir".into(),
        );
    }
    if let Some(schedule) = retention {
        schedule.validate().map_err(|error| error.to_string())?;
        if read_only || wal_path.is_some() || snapshot_path.is_some() || snapshot_every > 0 {
            return Err("E_CONFIG: receipt retention requires writable redb or memory mode".into());
        }
    }
    if db_path.is_some() && (wal_path.is_some() || snapshot_path.is_some() || snapshot_every > 0) {
        return Err("E_CONFIG: --db cannot be combined with WAL or snapshot options".into());
    }
    if read_only && db_path.is_none() {
        return Err("E_CONFIG: --read-only requires --db or --db-dir".into());
    }
    #[cfg(not(feature = "http"))]
    if http.is_some() {
        return Err("E_CONFIG: --http-addr requires building unionid with --features http".into());
    }
    #[cfg(feature = "http")]
    let validated_http = http
        .as_ref()
        .map(|options| validate_http_options(options, true))
        .transpose()?;
    #[cfg(feature = "http")]
    let no_tcp = validated_http.as_ref().is_some_and(|http| http.no_tcp);
    #[cfg(not(feature = "http"))]
    let no_tcp = false;

    let cache_size_bytes = redb_cache_mb.map(|mb| mb * 1024 * 1024);
    let engine = match db_path {
        Some(path) if read_only => {
            Engine::open_redb_read_only_with_optional_cache_size(path, cache_size_bytes)
        }
        Some(path) => Engine::open_redb_with_optional_cache_size(path, cache_size_bytes),
        None => Engine::open(wal_path, snapshot_path, snapshot_every),
    }
    .map_err(|e| e.to_string())?;

    let tcp_listener = if no_tcp {
        None
    } else {
        Some(TcpListener::bind(&addr).map_err(|e| format!("bind {addr}: {e}"))?)
    };
    #[cfg(feature = "http")]
    let bound_http = match validated_http {
        Some(validated) => {
            let listener = TcpListener::bind(validated.addrs.as_slice())
                .map_err(|e| format!("bind HTTP {}: {e}", http.as_ref().unwrap().addr))?;
            Some((
                listener,
                validated.config,
                validated.bearer_auth,
                validated.worker_threads,
            ))
        }
        None => None,
    };

    if let Some(listener) = &tcp_listener {
        println!(
            "unionid server listening on {}",
            listener.local_addr().map_err(|e| e.to_string())?
        );
    }
    #[cfg(feature = "http")]
    if let Some((listener, _, _, _)) = &bound_http {
        println!(
            "unionid HTTP server listening on http://{}",
            listener.local_addr().map_err(|e| e.to_string())?
        );
    }
    std::io::stdout().flush().map_err(|e| e.to_string())?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&shutdown);
    ctrlc::set_handler(move || signal.store(true, Ordering::Release))
        .map_err(|error| format!("install shutdown handler: {error}"))?;
    if let Some(schedule) = retention {
        eprintln!(
            "unionid receipt retention enabled: window={}s, interval={}s, max_receipts={}; pruned keys can execute again; require trusted UTC and a window longer than all retries",
            schedule.policy.min_age_seconds,
            schedule.interval_seconds,
            schedule.policy.max_receipts
        );
    }

    let concurrent = ConcurrentEngine::new(engine);
    let worker = retention
        .map(|schedule| concurrent.start_receipt_retention(schedule, Arc::clone(&shutdown)))
        .transpose()
        .map_err(|error| error.to_string())?;

    #[cfg(feature = "http")]
    let http_thread = bound_http.map(|(http_listener, config, bearer_auth, worker_threads)| {
        let http_engine = concurrent.clone();
        let http_shutdown = Arc::clone(&shutdown);
        std::thread::spawn(move || {
            let result = serve_http_until(
                http_listener,
                http_engine,
                config,
                bearer_auth,
                worker_threads,
                Arc::clone(&http_shutdown),
            );
            if result.is_err() {
                http_shutdown.store(true, Ordering::Release);
            }
            result
        })
    });

    let tcp_result = match tcp_listener {
        Some(listener) => {
            serve_until_concurrent(listener, concurrent.clone(), Arc::clone(&shutdown))
        }
        None => Ok(ServerStats {
            accepted_connections: 0,
            rejected_connections: 0,
            requests: 0,
            failed_requests: 0,
            concurrency: ConcurrencyStats::default(),
        }),
    };

    #[cfg(feature = "http")]
    let http_result = match http_thread {
        Some(handle) => {
            if tcp_result.is_err() {
                shutdown.store(true, Ordering::Release);
            }
            match handle.join() {
                Ok(result) => result,
                Err(_) => Err("HTTP server thread panicked".into()),
            }
        }
        None => Ok(()),
    };
    #[cfg(not(feature = "http"))]
    let http_result: Result<(), String> = Ok(());

    shutdown.store(true, Ordering::Release);
    let worker_result = match worker {
        Some(worker) => worker.stop().map_err(|error| error.to_string()),
        None => Ok(()),
    };

    let mut stats = tcp_result?;
    http_result?;
    worker_result?;
    stats.concurrency = concurrent.stats();
    drop(concurrent);
    eprintln!(
        "unionid server stopped: accepted={}, rejected={}, requests={}, failed={}, peak_reads={}, active_reads={}, queued_reads={}, active_writes={}, queued_writes={}",
        stats.accepted_connections,
        stats.rejected_connections,
        stats.requests,
        stats.failed_requests,
        stats.concurrency.peak_active_reads,
        stats.concurrency.active_reads,
        stats.concurrency.queued_reads,
        stats.concurrency.active_writes,
        stats.concurrency.queued_writes,
    );
    Ok(())
}

pub fn serve(listener: TcpListener, engine: Engine) -> Result<(), String> {
    serve_until(listener, engine, Arc::new(AtomicBool::new(false))).map(|_| ())
}

pub fn serve_until(
    listener: TcpListener,
    engine: Engine,
    shutdown: Arc<AtomicBool>,
) -> Result<ServerStats, String> {
    serve_until_concurrent(listener, ConcurrentEngine::new(engine), shutdown)
}

/// Serve with optional bounded maintenance, joining the worker on success or error.
pub fn serve_until_concurrent_with_retention(
    listener: TcpListener,
    engine: ConcurrentEngine,
    shutdown: Arc<AtomicBool>,
    retention: Option<ReceiptRetentionSchedule>,
) -> Result<ServerStats, String> {
    let worker = retention
        .map(|schedule| engine.start_receipt_retention(schedule, Arc::clone(&shutdown)))
        .transpose()
        .map_err(|error| error.to_string())?;
    let result = serve_until_concurrent(listener, engine.clone(), shutdown);
    if let Some(worker) = worker {
        worker.stop().map_err(|error| error.to_string())?;
    }
    result.map(|mut stats| {
        stats.concurrency = engine.stats();
        stats
    })
}

/// Serve TCP requests through a reusable concurrent execution boundary.
/// Keeping a clone lets an embedding application inspect live queue/active
/// counts or reuse the same committed state from an HTTP adapter.
pub fn serve_until_concurrent(
    listener: TcpListener,
    engine: ConcurrentEngine,
    shutdown: Arc<AtomicBool>,
) -> Result<ServerStats, String> {
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("set listener nonblocking: {error}"))?;
    let stats = Arc::new(RuntimeStats::default());
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                // BSD platforms can inherit O_NONBLOCK from the listener on an
                // accepted socket. Connection workers use bounded read/write
                // timeouts and blocking I/O, so normalize the socket before a
                // large response can surface EAGAIN or a partial frame.
                stream
                    .set_nonblocking(false)
                    .map_err(|error| format!("set accepted connection blocking: {error}"))?;
                if stats.active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                    stats.active.fetch_sub(1, Ordering::AcqRel);
                    stats.rejected.fetch_add(1, Ordering::Relaxed);
                    engine.inner.metrics.connection_rejected();
                    if let Err(error) = reject_busy(stream) {
                        eprintln!("reject client: {error}");
                    }
                    continue;
                }
                stats.accepted.fetch_add(1, Ordering::Relaxed);
                engine.inner.metrics.connection_accepted();
                let engine = engine.clone();
                let stats = Arc::clone(&stats);
                let shutdown = Arc::clone(&shutdown);
                std::thread::spawn(move || {
                    struct Connection(Arc<RuntimeStats>, ConcurrentEngine);
                    impl Drop for Connection {
                        fn drop(&mut self) {
                            self.0.active.fetch_sub(1, Ordering::AcqRel);
                            self.1.inner.metrics.connection_closed();
                        }
                    }
                    let _connection = Connection(Arc::clone(&stats), engine.clone());
                    if let Err(error) = handle(stream, engine, shutdown, stats) {
                        eprintln!("client error: {error}");
                    }
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(CONNECTION_POLL);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("accept: {error}")),
        }
    }
    while stats.active.load(Ordering::Acquire) != 0 {
        std::thread::sleep(CONNECTION_POLL);
    }
    let concurrency = engine.stats();
    drop(engine);
    Ok(stats.snapshot(concurrency))
}

fn reject_busy(mut stream: TcpStream) -> Result<(), String> {
    // Rejection must not create another worker or leave the accept loop waiting
    // indefinitely on a client that does not read its response.
    stream
        .set_write_timeout(Some(Duration::from_millis(100)))
        .map_err(|e| format!("set rejection timeout: {e}"))?;
    write_response(
        &mut stream,
        &OutgoingResponse::Legacy(Box::new(QueryResponse::failure(Error::new(
            "E_BUSY",
            "active connection limit reached; retry after a connection closes",
        )))),
    )?;
    // Closing with unread request bytes can reset the connection and discard
    // E_BUSY. Half-close first, then give the client a bounded chance to finish.
    if let Err(error) = stream.shutdown(Shutdown::Write)
        && !matches!(
            error.kind(),
            std::io::ErrorKind::NotConnected | std::io::ErrorKind::InvalidInput
        )
    {
        return Err(error.to_string());
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut remaining = MAX_FRAME_BYTES + 1;
    let mut buffer = [0; 4096];
    while remaining > 0 {
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        let size = remaining.min(buffer.len());
        match stream.read(&mut buffer[..size]) {
            Ok(0) => break,
            Ok(n) => remaining -= n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break, // Timeout or disconnected peer; rejection is done.
        }
    }
    Ok(())
}

fn write_response(stream: &mut TcpStream, response: &impl Serialize) -> Result<(), String> {
    let encoded = encode_limited(response).unwrap_or_else(|_| {
        serde_json::to_vec(&QueryResponse::failure(Error::new(
            "E_LIMIT",
            format!("response exceeds {MAX_RESPONSE_BYTES} byte limit"),
        )))
        .expect("limit response serialization cannot fail")
    });
    write_encoded(stream, &encoded)
}

fn write_outgoing_response(
    stream: &mut TcpStream,
    response: &OutgoingResponse,
) -> Result<bool, String> {
    let encoded = encode_limited(response);
    let limited = encoded.is_err();
    let encoded = encoded.unwrap_or_else(|_| {
        let fallback = response.limit_fallback();
        serde_json::to_vec(&fallback).expect("limit response serialization cannot fail")
    });
    write_encoded(stream, &encoded)?;
    Ok(limited)
}

fn write_encoded(stream: &mut TcpStream, encoded: &[u8]) -> Result<(), String> {
    stream
        .write_all(encoded)
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("write response: {e}"))
}

fn encode_limited(response: &impl Serialize) -> Result<Vec<u8>, serde_json::Error> {
    struct LimitedWriter(Vec<u8>);
    impl Write for LimitedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0.len().saturating_add(bytes.len()) > MAX_RESPONSE_BYTES {
                return Err(std::io::Error::other("response limit exceeded"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = LimitedWriter(Vec::new());
    serde_json::to_writer(&mut writer, response)?;
    Ok(writer.0)
}

fn handle(
    mut writer: TcpStream,
    engine: ConcurrentEngine,
    shutdown: Arc<AtomicBool>,
    stats: Arc<RuntimeStats>,
) -> Result<(), String> {
    writer
        .set_read_timeout(Some(CONNECTION_POLL))
        .map_err(|e| e.to_string())?;
    writer
        .set_write_timeout(Some(IDLE_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(writer.try_clone().map_err(|e| e.to_string())?);
    let mut idle_deadline = Instant::now() + IDLE_TIMEOUT;
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut line = String::new();
        let n = loop {
            let remaining = (MAX_FRAME_BYTES + 1).saturating_sub(line.len());
            if remaining == 0 {
                break line.len();
            }
            match (&mut reader).take(remaining as u64).read_line(&mut line) {
                Ok(n) => break n,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if shutdown.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    if Instant::now() >= idle_deadline {
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(format!("read request: {error}")),
            }
        };
        if n == 0 && line.is_empty() {
            return Ok(());
        }
        idle_deadline = Instant::now() + IDLE_TIMEOUT;
        let oversized = line.len() > MAX_FRAME_BYTES;
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        stats.requests.fetch_add(1, Ordering::Relaxed);
        let quit = input.eq_ignore_ascii_case("quit") || input.eq_ignore_ascii_case("exit");
        if !oversized && input.starts_with('{') && is_stream_envelope(input) {
            let failed = handle_stream_request(&mut writer, input, &engine, Arc::clone(&shutdown))?;
            if failed {
                stats.failed.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(());
        }
        let response = if oversized {
            OutgoingResponse::Legacy(Box::new(QueryResponse::failure(Error::new(
                "E_LIMIT",
                "request frame too large",
            ))))
        } else if quit {
            OutgoingResponse::Legacy(Box::new(QueryResponse::ok_message("bye")))
        } else {
            if input.starts_with('{') {
                execute_json_request_concurrent(input, &engine, &shutdown)
            } else {
                OutgoingResponse::Legacy(Box::new(engine.execute_until(
                    input,
                    Instant::now() + EXECUTION_TIMEOUT,
                    Some(&shutdown),
                )))
            }
        };
        let failed = !response.ok();
        let limited = write_outgoing_response(&mut writer, &response)?;
        if failed || limited {
            stats.failed.fetch_add(1, Ordering::Relaxed);
        }
        if oversized {
            drain_after_response(&mut writer, &mut reader)?;
            return Ok(());
        }
        if quit {
            return Ok(());
        }
    }
}

fn is_stream_envelope(input: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(input)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .is_some_and(|object| object.contains_key("stream_version"))
}

fn handle_stream_request(
    writer: &mut TcpStream,
    input: &str,
    engine: &ConcurrentEngine,
    shutdown: Arc<AtomicBool>,
) -> Result<bool, String> {
    let decoded = serde_json::from_str::<serde_json::Value>(input)
        .map_err(|error| format!("decode stream envelope after stream classification: {error}"))?;
    let fallback_request_id = decoded
        .get("request_id")
        .or_else(|| {
            decoded
                .get("request")
                .and_then(|request| request.get("request_id"))
        })
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let request = match serde_json::from_value::<crate::stream::Request>(decoded) {
        Ok(request) => request,
        Err(error) => {
            write_response(
                writer,
                &crate::stream::error_response(
                    fallback_request_id,
                    Error::new("E_PROTOCOL", format!("invalid stream request: {error}")),
                ),
            )?;
            return Ok(true);
        }
    };
    match request {
        crate::stream::Request::Cancel {
            stream_version,
            request_id,
            operation_id,
        } => {
            if stream_version != crate::stream::VERSION {
                write_response(
                    writer,
                    &crate::stream::error_response(
                        request_id,
                        Error::new("E_STREAM_VERSION", "supported stream version is 1"),
                    ),
                )?;
                return Ok(true);
            }
            match crate::stream::cancel(engine, request_id.clone(), operation_id) {
                Ok(response) => {
                    write_response(writer, &response)?;
                    Ok(false)
                }
                Err(error) => {
                    write_response(writer, &crate::stream::error_response(request_id, error))?;
                    Ok(true)
                }
            }
        }
        crate::stream::Request::Query {
            stream_version,
            request,
        } => {
            let request_id = request.request_id.clone();
            if stream_version != crate::stream::VERSION {
                write_response(
                    writer,
                    &crate::stream::error_response(
                        request_id,
                        Error::new("E_STREAM_VERSION", "supported stream version is 1"),
                    ),
                )?;
                return Ok(true);
            }
            let accepted = match crate::stream::accept(
                engine,
                request,
                Instant::now() + EXECUTION_TIMEOUT,
                Some(shutdown),
            ) {
                Ok(accepted) => accepted,
                Err(error) => {
                    write_response(writer, &crate::stream::error_response(request_id, error))?;
                    return Ok(true);
                }
            };
            writer
                .set_write_timeout(Some(STREAM_WRITE_TIMEOUT))
                .map_err(|error| format!("set stream write timeout: {error}"))?;
            writer
                .write_all(accepted.accepted_bytes())
                .and_then(|_| writer.flush())
                .map_err(|error| format!("write accepted stream frame: {error}"))?;
            let receiver = accepted.start();
            while let Ok(chunk) = receiver.recv() {
                writer
                    .write_all(chunk.as_bytes())
                    .and_then(|_| writer.flush())
                    .map_err(|error| format!("write stream frame: {error}"))?;
            }
            Ok(false)
        }
    }
}

fn execute_json_request_concurrent(
    input: &str,
    engine: &ConcurrentEngine,
    shutdown: &AtomicBool,
) -> OutgoingResponse {
    let decoded = match serde_json::from_str::<serde_json::Value>(input) {
        Ok(decoded) => decoded,
        Err(error) => {
            return legacy_error(Error::new(
                "E_PROTOCOL",
                format!("expected a JSON request object: {error}"),
            ));
        }
    };
    let versioned = decoded
        .as_object()
        .is_some_and(|object| object.contains_key("version"));
    if !versioned {
        return match serde_json::from_value::<LegacyRequest>(decoded) {
            Ok(request) => OutgoingResponse::Legacy(Box::new(engine.execute_until(
                &request.query,
                Instant::now() + EXECUTION_TIMEOUT,
                Some(shutdown),
            ))),
            Err(error) => legacy_error(Error::new(
                "E_PROTOCOL",
                format!("expected JSON object with a query string: {error}"),
            )),
        };
    }
    let request_id = decoded
        .get("request_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let version = decoded
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or(VERSION);
    let request = match serde_json::from_value::<ProtocolRequest>(decoded) {
        Ok(request) => request,
        Err(error) => {
            let mut response = ProtocolResponse::failure(
                request_id,
                Error::new("E_PROTOCOL", format!("invalid versioned request: {error}")),
                engine.schema_info(),
            );
            response.version = version;
            return OutgoingResponse::Versioned(Box::new(response));
        }
    };
    OutgoingResponse::Versioned(Box::new(engine.execute_protocol_request_until_shutdown(
        request,
        Instant::now() + EXECUTION_TIMEOUT,
        Some(shutdown),
    )))
}

fn drain_after_response(writer: &mut TcpStream, reader: &mut impl Read) -> Result<(), String> {
    if let Err(error) = writer.shutdown(Shutdown::Write)
        && !matches!(
            error.kind(),
            std::io::ErrorKind::NotConnected | std::io::ErrorKind::InvalidInput
        )
    {
        return Err(error.to_string());
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut remaining = MAX_FRAME_BYTES + 1;
    let mut buffer = [0; 4096];
    while remaining > 0 {
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        writer
            .set_read_timeout(Some(timeout))
            .map_err(|error| error.to_string())?;
        let size = remaining.min(buffer.len());
        match reader.read(&mut buffer[..size]) {
            Ok(0) => break,
            Ok(read) => remaining -= read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    Ok(())
}

#[cfg(test)]
fn execute_json_request(input: &str, engine: &mut Engine) -> OutgoingResponse {
    let decoded = match serde_json::from_str::<serde_json::Value>(input) {
        Ok(decoded) => decoded,
        Err(error) => {
            return legacy_error(Error::new(
                "E_PROTOCOL",
                format!("expected a JSON request object: {error}"),
            ));
        }
    };
    let versioned = decoded
        .as_object()
        .is_some_and(|object| object.contains_key("version"));
    if !versioned {
        return match serde_json::from_value::<LegacyRequest>(decoded) {
            Ok(request) => OutgoingResponse::Legacy(Box::new(engine.execute_with_params_until(
                &request.query,
                std::collections::BTreeMap::new(),
                None,
                Instant::now() + EXECUTION_TIMEOUT,
            ))),
            Err(error) => legacy_error(Error::new(
                "E_PROTOCOL",
                format!("expected JSON object with a query string: {error}"),
            )),
        };
    }
    let request_id = decoded
        .get("request_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let version = decoded
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or(VERSION);
    let request = match serde_json::from_value::<ProtocolRequest>(decoded) {
        Ok(request) => request,
        Err(error) => {
            let mut response = ProtocolResponse::failure(
                request_id,
                Error::new("E_PROTOCOL", format!("invalid versioned request: {error}")),
                engine.schema_info(),
            );
            response.version = version;
            return OutgoingResponse::Versioned(Box::new(response));
        }
    };
    OutgoingResponse::Versioned(Box::new(execute_protocol_request(engine, request)))
}

/// Execute the stable versioned data protocol independently of its transport.
///
/// TCP uses this directly, and HTTP adapters can deserialize the same
/// `ProtocolRequest` and serialize the returned `ProtocolResponse` without
/// duplicating version, parameter, schema, or introspection semantics.
pub fn execute_protocol_request(engine: &mut Engine, request: ProtocolRequest) -> ProtocolResponse {
    execute_protocol_request_until(engine, request, Instant::now() + EXECUTION_TIMEOUT)
}

/// Execute a versioned protocol request with an adapter-owned deadline.
///
/// HTTP adapters can use a shorter service budget while retaining the exact
/// validation, page, typed-value, and error semantics used by the TCP server.
pub fn execute_protocol_request_until(
    engine: &mut Engine,
    request: ProtocolRequest,
    deadline: Instant,
) -> ProtocolResponse {
    let version = request.version;
    let mut response = execute_versioned_request(engine, request, deadline);
    response.version = version;
    response.storage_outcome_uncertain = response
        .error
        .as_ref()
        .is_some_and(|error| error.code == "E_STORAGE")
        && engine.durable_outcome_uncertain();
    response.mutation_profile = engine.last_mutation_profile();
    response
}

fn execute_versioned_request(
    engine: &mut Engine,
    request: ProtocolRequest,
    deadline: Instant,
) -> ProtocolResponse {
    if !supported_version(request.version) {
        return ProtocolResponse::failure(
            request.request_id,
            Error::new(
                "E_PROTOCOL_VERSION",
                format!(
                    "unsupported protocol version {}; supported versions are 1 and 2",
                    request.version
                ),
            ),
            engine.schema_info(),
        );
    }
    if request.request_id.len() > MAX_REQUEST_ID_BYTES {
        return ProtocolResponse::failure(
            request.request_id,
            Error::new(
                "E_LIMIT",
                format!("request_id exceeds {MAX_REQUEST_ID_BYTES} byte limit"),
            ),
            engine.schema_info(),
        );
    }
    if let Some(operation) = request.receipts {
        if !request.query.is_empty()
            || !request.params.is_empty()
            || request.schema.is_some()
            || request.introspect.is_some()
            || request.idempotency_key.is_some()
            || request.page.is_some()
        {
            return ProtocolResponse::failure(
                request.request_id,
                Error::new(
                    "E_PROTOCOL",
                    "receipt operations cannot include query, params, schema, introspection, an idempotency key, or page",
                ),
                engine.schema_info(),
            );
        }
        let result = match operation {
            ReceiptOperation::Status => engine
                .idempotency_status()
                .map(ReceiptOperationResult::Status),
            ReceiptOperation::Prune { options, confirm } if confirm => engine
                .prune_idempotency_receipts(options)
                .map(ReceiptOperationResult::Prune),
            ReceiptOperation::Prune { options, .. } => engine
                .plan_idempotency_prune(options)
                .map(ReceiptOperationResult::Prune),
        };
        return match result {
            Ok(result) => ProtocolResponse::from_receipt_operation(
                request.request_id,
                result,
                engine.schema_info(),
            ),
            Err(error) => {
                ProtocolResponse::failure(request.request_id, error, engine.schema_info())
            }
        };
    }
    if request.introspect.is_some() {
        if request.idempotency_key.is_some() {
            return ProtocolResponse::failure(
                request.request_id,
                Error::new(
                    "E_IDEMPOTENCY_NOT_MUTATION",
                    "idempotency keys are not valid for introspection requests",
                ),
                engine.schema_info(),
            );
        }
        if !request.query.is_empty()
            || !request.params.is_empty()
            || request.schema.is_some()
            || request.page.is_some()
        {
            return ProtocolResponse::failure(
                request.request_id,
                Error::new(
                    "E_PROTOCOL",
                    "introspection requests cannot include query, params, schema, or page",
                ),
                engine.schema_info(),
            );
        }
        if request.version == VERSION
            && let Err(error) = engine.preflight_protocol_v1_introspection()
        {
            return ProtocolResponse::failure(request.request_id, error, engine.schema_info());
        }
        return introspection_protocol_response(request.request_id, engine.introspection());
    }
    let digest = if request.idempotency_key.is_some() {
        match request.canonical_digest() {
            Ok(digest) => Some(digest),
            Err(error) => {
                return ProtocolResponse::failure(request.request_id, error, engine.schema_info());
            }
        }
    } else {
        None
    };
    if request.idempotency_key.is_some() && request.page.is_some() {
        return ProtocolResponse::failure(
            request.request_id,
            Error::new(
                "E_PAGE_SHAPE",
                "page requests are read-only and cannot use an idempotency key",
            ),
            engine.schema_info(),
        );
    }
    let parameters = match request.decode_params() {
        Ok(parameters) => parameters,
        Err(error) => {
            return ProtocolResponse::failure(request.request_id, error, engine.schema_info());
        }
    };
    if request.version == VERSION {
        let replay = match (&request.idempotency_key, &digest) {
            (Some(key), Some(digest)) => match engine.preflight_protocol_v1_receipt(key, digest) {
                Ok(replay) => replay,
                Err(error) => {
                    return ProtocolResponse::failure(
                        request.request_id,
                        error,
                        engine.schema_info(),
                    );
                }
            },
            _ => false,
        };
        if !replay
            && let Err(error) =
                engine.preflight_protocol_v1(&request.query, &parameters, request.page.clone())
        {
            return ProtocolResponse::failure(request.request_id, error, engine.schema_info());
        }
    }
    if let (Some(key), Some(digest)) = (request.idempotency_key, digest) {
        return match engine.execute_idempotent_with_params_until(
            &key,
            &digest,
            &request.query,
            parameters,
            request.schema.as_ref(),
            deadline,
        ) {
            Ok(result) => ProtocolResponse::from_idempotent(request.request_id, key, result),
            Err(error) => {
                ProtocolResponse::failure(request.request_id, error, engine.schema_info())
            }
        };
    }
    let response = if let Some(page) = request.page {
        engine.execute_with_params_page_until(
            &request.query,
            parameters,
            request.schema.as_ref(),
            page,
            deadline,
        )
    } else {
        engine.execute_with_params_until(
            &request.query,
            parameters,
            request.schema.as_ref(),
            deadline,
        )
    };
    ProtocolResponse::from_query(request.request_id, response)
}

fn introspection_protocol_response(
    request_id: String,
    introspection: crate::Introspection,
) -> ProtocolResponse {
    let schema = introspection.schema.clone();
    match serde_json::to_vec(&introspection) {
        Ok(encoded) if encoded.len() <= MAX_INTROSPECTION_BYTES => {
            ProtocolResponse::from_introspection(request_id, introspection)
        }
        Ok(_) => ProtocolResponse::failure(
            request_id,
            Error::new(
                "E_LIMIT",
                format!("introspection exceeds {MAX_INTROSPECTION_BYTES} byte response limit"),
            ),
            schema,
        ),
        Err(error) => ProtocolResponse::failure(
            request_id,
            Error::new("E_PROTOCOL", format!("encode introspection: {error}")),
            schema,
        ),
    }
}

fn legacy_error(error: Error) -> OutgoingResponse {
    OutgoingResponse::Legacy(Box::new(QueryResponse::failure(error)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for(predicate: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !predicate() {
            assert!(Instant::now() < deadline, "condition did not become true");
            std::thread::yield_now();
        }
    }

    #[test]
    fn queue_wait_lifetime_counters_saturate_instead_of_wrapping() {
        let admissions = AtomicU64::new(u64::MAX);
        let total = AtomicU64::new(u64::MAX);
        let maximum = AtomicU64::new(0);
        record_wait(&admissions, &total, &maximum, Duration::from_micros(7));
        assert_eq!(admissions.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(total.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(maximum.load(Ordering::Relaxed), 7);
    }

    #[test]
    fn read_snapshot_observes_one_commit_without_blocking_the_next_write() {
        let shared = ConcurrentEngine::new(Engine::memory());
        assert!(shared.execute("create table items (id int, value text)").ok);
        assert!(shared.execute("insert items {id: 1, value: \"before\"}").ok);

        let mut permit = shared
            .acquire_read(Instant::now() + Duration::from_secs(2), None)
            .unwrap();
        let mut snapshot = { shared.inner.engine.lock().unwrap().read_snapshot() };
        permit.start();
        let writer = shared.clone();
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let response = writer.execute("update items | set value = \"after\"");
            sent.send(response).unwrap();
        });
        let write = received
            .recv_timeout(Duration::from_secs(2))
            .expect("a held read snapshot must not retain the writer mutex");
        assert!(write.ok, "{}", write.message);

        let old = snapshot.execute("from items | select value");
        assert!(old.ok, "{}", old.message);
        assert!(matches!(
            &old.rows[0]["value"],
            crate::Value::Text(value) if value == "before"
        ));
        drop(permit);

        let current = shared.execute("from items | select value");
        assert!(current.ok, "{}", current.message);
        assert!(matches!(
            &current.rows[0]["value"],
            crate::Value::Text(value) if value == "after"
        ));
        assert_eq!(shared.stats().peak_active_reads, 1);
    }

    #[test]
    fn read_snapshot_admission_is_bounded_and_shutdown_aware() {
        let shared = ConcurrentEngine::new(Engine::memory());
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut permits = (0..MAX_CONCURRENT_READS)
            .map(|_| {
                let mut permit = shared.acquire_read(deadline, None).unwrap();
                permit.start();
                permit
            })
            .collect::<Vec<_>>();
        assert_eq!(shared.stats().active_reads, MAX_CONCURRENT_READS);

        let waiting = shared.clone();
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut permit = waiting
                .acquire_read(Instant::now() + Duration::from_secs(2), None)
                .unwrap();
            permit.start();
            sent.send(true).unwrap();
        });
        wait_for(|| shared.stats().queued_reads == 1);
        permits.pop();
        assert!(received.recv_timeout(Duration::from_secs(2)).unwrap());

        let shutdown = AtomicBool::new(true);
        let error = shared
            .acquire_read(Instant::now() + Duration::from_secs(2), Some(&shutdown))
            .err()
            .unwrap();
        assert_eq!(error.code, "E_SHUTDOWN");
        drop(permits);
        wait_for(|| shared.stats().active_reads == 0);
        let stats = shared.stats();
        assert_eq!(stats.max_active_reads, MAX_CONCURRENT_READS);
        assert_eq!(stats.read_admissions, (MAX_CONCURRENT_READS + 1) as u64);
        assert!(stats.read_queue_wait_micros >= stats.max_read_queue_wait_micros);
        assert!(stats.max_read_queue_wait_micros > 0);
    }

    #[test]
    fn service_stats_expose_a_queued_writer() {
        let shared = ConcurrentEngine::new(Engine::memory());
        let lock = shared.inner.engine.lock().unwrap();
        let waiting = shared.clone();
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            sent.send(waiting.execute("create table items (id int)"))
                .unwrap()
        });
        wait_for(|| shared.stats().queued_writes == 1);
        assert_eq!(shared.stats().active_writes, 0);
        drop(lock);
        assert!(received.recv_timeout(Duration::from_secs(2)).unwrap().ok);
        let stats = shared.stats();
        assert_eq!(stats.queued_writes, 0);
        assert_eq!(stats.write_admissions, 1);
        assert!(stats.write_queue_wait_micros >= stats.max_write_queue_wait_micros);
        assert!(stats.max_write_queue_wait_micros > 0);
    }

    #[test]
    fn operation_cancellation_is_targeted_and_terminal_results_are_stable() {
        let shared = ConcurrentEngine::new(Engine::memory());
        assert!(shared.execute("create table items (id int)").ok);
        assert!(shared.execute("insert items {id: 1}").ok);
        let deadline = Instant::now() + Duration::from_secs(2);
        let cancelled = shared
            .register_read(ProtocolRequest::query("cancelled", "from items"), deadline)
            .unwrap();
        let completed = shared
            .register_read(ProtocolRequest::query("completed", "from items"), deadline)
            .unwrap();
        let cancelled_id = cancelled.id().to_owned();
        let completed_id = completed.id().to_owned();

        assert_ne!(cancelled_id, completed_id);
        assert!(cancelled_id.starts_with("o1."));
        assert_eq!(shared.stats().registered_operations, 2);
        assert_eq!(
            shared.cancel(&cancelled_id).unwrap().status,
            CancelStatus::Accepted
        );
        assert_eq!(
            shared.cancel(&cancelled_id).unwrap().status,
            CancelStatus::Accepted
        );

        let cancelled_response = cancelled.start();
        assert_eq!(cancelled_response.error.unwrap().code, "E_CANCELLED");
        let completed_response = completed.start();
        assert!(completed_response.ok, "{}", completed_response.message);
        assert_eq!(completed_response.rows.len(), 1);

        assert_eq!(
            shared.cancel(&cancelled_id).unwrap(),
            CancelResult {
                status: CancelStatus::AlreadyTerminal,
                outcome: Some(OperationOutcome::Cancelled),
            }
        );
        assert_eq!(
            shared.cancel(&completed_id).unwrap(),
            CancelResult {
                status: CancelStatus::AlreadyTerminal,
                outcome: Some(OperationOutcome::Completed),
            }
        );
        let unknown = format!("o1.{}", URL_SAFE_NO_PAD.encode([9_u8; 16]));
        assert_eq!(
            shared.cancel(&unknown).unwrap().status,
            CancelStatus::Unknown
        );
        assert_eq!(
            shared.cancel("not-an-operation").unwrap_err().code,
            "E_OPERATION_ID"
        );
        assert_eq!(shared.stats().registered_operations, 0);
        assert_eq!(shared.stats().cancelled_operations, 1);
    }

    #[test]
    fn operation_registry_is_bounded_and_dropped_handles_release_capacity() {
        let shared = ConcurrentEngine::new(Engine::memory());
        let deadline = Instant::now() + Duration::from_secs(2);
        let operations = (0..MAX_READ_OPERATIONS)
            .map(|index| {
                shared
                    .register_read(
                        ProtocolRequest::query(format!("read-{index}"), "from missing"),
                        deadline,
                    )
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(shared.stats().registered_operations, MAX_READ_OPERATIONS);
        assert_eq!(shared.stats().max_read_operations, MAX_READ_OPERATIONS);
        let error = shared
            .register_read(ProtocolRequest::query("overflow", "from missing"), deadline)
            .err()
            .unwrap();
        assert_eq!(error.code, "E_OPERATION_CAPACITY");
        drop(operations);
        assert_eq!(shared.stats().registered_operations, 0);
    }

    #[test]
    fn queued_and_executing_operations_cancel_without_leaking_read_slots() {
        let shared = ConcurrentEngine::new(Engine::memory());
        assert!(shared.execute("create table items (id int)").ok);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut permits = (0..MAX_CONCURRENT_READS)
            .map(|_| {
                let mut permit = shared.acquire_read(deadline, None).unwrap();
                permit.start();
                permit
            })
            .collect::<Vec<_>>();
        let queued = shared
            .register_read(ProtocolRequest::query("queued", "from items"), deadline)
            .unwrap();
        let queued_id = queued.id().to_owned();
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || sent.send(queued.start()).unwrap());
        wait_for(|| shared.stats().queued_operations == 1);
        assert_eq!(
            shared.cancel(&queued_id).unwrap().status,
            CancelStatus::Accepted
        );
        let response = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(response.error.unwrap().code, "E_CANCELLED");
        assert_eq!(shared.stats().registered_operations, 0);
        assert_eq!(shared.stats().active_reads, MAX_CONCURRENT_READS);
        drop(permits.pop());
        drop(permits);
        wait_for(|| shared.stats().active_reads == 0);

        let running = shared
            .register_read(
                ProtocolRequest::query("executing", "from items"),
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        let running_id = running.id().to_owned();
        let engine_lock = shared.inner.engine.lock().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || sent.send(running.start()).unwrap());
        wait_for(|| shared.stats().executing_operations == 1);
        assert_eq!(
            shared.cancel(&running_id).unwrap().status,
            CancelStatus::Accepted
        );
        drop(engine_lock);
        let response = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(response.error.unwrap().code, "E_CANCELLED");
        wait_for(|| shared.stats().active_reads == 0);
        assert_eq!(shared.stats().registered_operations, 0);
    }

    #[test]
    fn operation_deadline_shutdown_and_shape_failures_are_bounded() {
        let shared = ConcurrentEngine::new(Engine::memory());
        let mutation = shared
            .register_read(
                ProtocolRequest::query("mutation", "create table forbidden (id int)"),
                Instant::now() + Duration::from_secs(2),
            )
            .err()
            .unwrap();
        assert_eq!(mutation.code, "E_STREAM_SHAPE");
        let page = ProtocolRequest::query("page", "from items")
            .with_page(crate::query::PageSpec::forward(1));
        assert_eq!(
            shared
                .register_read(page, Instant::now() + Duration::from_secs(2))
                .err()
                .unwrap()
                .code,
            "E_STREAM_SHAPE"
        );
        assert_eq!(
            shared.execute("from forbidden").error.unwrap().code,
            "E_TABLE"
        );

        let expired = shared
            .register_read(
                ProtocolRequest::query("expired", "from missing"),
                Instant::now() - Duration::from_millis(1),
            )
            .unwrap()
            .start();
        assert_eq!(expired.error.unwrap().code, "E_TIMEOUT");

        let shutdown = Arc::new(AtomicBool::new(true));
        let stopped = shared
            .register_read_with_shutdown(
                ProtocolRequest::query("shutdown", "from missing"),
                Instant::now() + Duration::from_secs(2),
                Some(shutdown),
            )
            .unwrap()
            .start();
        assert_eq!(stopped.error.unwrap().code, "E_SHUTDOWN");
        assert_eq!(shared.stats().registered_operations, 0);
    }

    #[test]
    fn tcp_cancel_control_stops_the_target_queued_stream() {
        let shared = ConcurrentEngine::new(Engine::memory());
        assert!(shared.execute("create table items (id int)").ok);
        let deadline = Instant::now() + Duration::from_secs(2);
        let permits = (0..MAX_CONCURRENT_READS)
            .map(|_| {
                let mut permit = shared.acquire_read(deadline, None).unwrap();
                permit.start();
                permit
            })
            .collect::<Vec<_>>();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&shutdown);
        let server_engine = shared.clone();
        let server = std::thread::spawn(move || {
            serve_until_concurrent(listener, server_engine, signal).unwrap()
        });

        let mut query = TcpStream::connect(address).unwrap();
        serde_json::to_writer(
            &mut query,
            &crate::stream::Request::Query {
                stream_version: crate::stream::VERSION,
                request: ProtocolRequest::query("queued-stream", "from items"),
            },
        )
        .unwrap();
        query.write_all(b"\n").unwrap();
        query.flush().unwrap();
        let mut query = BufReader::new(query);
        let mut line = String::new();
        query.read_line(&mut line).unwrap();
        let accepted: crate::stream::Frame = serde_json::from_str(&line).unwrap();
        let crate::stream::Frame::Accepted { operation_id, .. } = accepted else {
            panic!("stream must begin with accepted")
        };
        wait_for(|| shared.stats().queued_operations == 1);

        let mut cancel = TcpStream::connect(address).unwrap();
        serde_json::to_writer(
            &mut cancel,
            &crate::stream::Request::Cancel {
                stream_version: crate::stream::VERSION,
                request_id: "cancel-queued".into(),
                operation_id,
            },
        )
        .unwrap();
        cancel.write_all(b"\n").unwrap();
        cancel.flush().unwrap();
        let mut cancel_line = String::new();
        BufReader::new(cancel).read_line(&mut cancel_line).unwrap();
        let cancelled: crate::stream::CancelResponse = serde_json::from_str(&cancel_line).unwrap();
        assert_eq!(cancelled.result.status, CancelStatus::Accepted);

        line.clear();
        query.read_line(&mut line).unwrap();
        let terminal: crate::stream::Frame = serde_json::from_str(&line).unwrap();
        assert!(
            matches!(terminal, crate::stream::Frame::Error { error, .. } if error.code == "E_CANCELLED")
        );
        drop(permits);
        shutdown.store(true, Ordering::Release);
        let stats = server.join().unwrap();
        assert_eq!(stats.concurrency.registered_operations, 0);
    }

    #[test]
    fn response_encoder_stops_at_the_byte_limit() {
        let small = OutgoingResponse::Legacy(Box::new(QueryResponse::ok_message("ok")));
        assert!(encode_limited(&small).is_ok());
        let oversized = OutgoingResponse::Versioned(Box::new(ProtocolResponse::from_query(
            "large-request",
            QueryResponse::ok_message("x".repeat(MAX_RESPONSE_BYTES)),
        )));
        assert!(encode_limited(&oversized).is_err());
        let fallback = oversized.limit_fallback();
        assert_eq!(fallback["request_id"], "large-request");
        assert_eq!(fallback["error"]["code"], "E_LIMIT");
    }

    #[test]
    fn introspection_has_a_smaller_explicit_response_limit() {
        let mut introspection = Engine::memory().introspection();
        introspection.schema_source = "x".repeat(MAX_INTROSPECTION_BYTES + 1);
        let response = introspection_protocol_response("large-introspection".into(), introspection);
        assert_eq!(response.request_id, "large-introspection");
        assert_eq!(response.error.unwrap().code, "E_LIMIT");
    }

    #[test]
    fn oversized_request_ids_are_rejected_before_mutations() {
        let mut engine = Engine::memory();
        let input = serde_json::json!({
            "version": VERSION,
            "request_id": "x".repeat(MAX_REQUEST_ID_BYTES + 1),
            "query": "create table items (id int)"
        })
        .to_string();
        let OutgoingResponse::Versioned(response) = execute_json_request(&input, &mut engine)
        else {
            panic!("versioned request must receive a versioned response");
        };
        assert_eq!(response.error.unwrap().code, "E_LIMIT");
        assert_eq!(engine.execute("from items").error.unwrap().code, "E_TABLE");
    }

    #[test]
    fn version_two_parse_and_limit_errors_keep_the_request_version() {
        let mut engine = Engine::memory();
        let input = r#"{"version":2,"request_id":"bad-v2","query":"create table items (id int)","unknown":true}"#;
        let OutgoingResponse::Versioned(response) = execute_json_request(input, &mut engine) else {
            panic!("expected a versioned response");
        };
        assert_eq!(response.version, 2);
        assert_eq!(response.request_id, "bad-v2");
        assert_eq!(response.error.unwrap().code, "E_PROTOCOL");
        assert_eq!(engine.execute("from items").error.unwrap().code, "E_TABLE");
        let mut response =
            ProtocolResponse::from_query("large-v2", QueryResponse::ok_message("ok"));
        response.version = 2;
        let fallback = OutgoingResponse::Versioned(Box::new(response)).limit_fallback();
        assert_eq!(fallback["version"], 2);
        assert_eq!(fallback["error"]["code"], "E_LIMIT");
    }
}
