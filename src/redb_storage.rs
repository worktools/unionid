//! Transactional redb storage for the durable Engine mode.

mod maintenance_journal;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use redb::{
    CompactionError as RedbCompactionError, Database as RedbDatabase, Durability, ReadableDatabase,
    ReadableTable, ReadableTableMetadata, TableDefinition, TableHandle,
};
use sha2::{Digest, Sha256};

use crate::backup::incremental::{ArchiveFrame, ArchiveHeader, BaselineSource, JournalSource};
use crate::codec::{MAP_VALUE_CODEC_VERSION, PRODUCTION_VALUE_CODEC_VERSION, VALUE_CODEC_VERSION};
use crate::db::{Database, DurableCatalogEntry, DurableMeta, DurableTable, LogicalWriteSet};
use crate::error::{Error, Result};
use crate::idempotency::{
    IdempotencyReceipt, MAX_IDEMPOTENCY_RECEIPT_BYTES, MAX_IDEMPOTENCY_TOTAL_BYTES, ReceiptMap,
    encoded_receipt, ensure_legacy_receipts, validate_receipts,
};
use crate::introspection::StorageVersions;
use crate::migration::{MigrationEntry, MigrationFile};
use crate::model::Value;
use crate::profile::{
    DurableCommitMode, DurableCommitProfile, StorageCheckProfile, StorageOpenProfile,
};
use crate::row_source::{
    EncodedIndexBounds, IndexHit, IndexHitCursor, RowBatch, RowBatchCursor, SOURCE_BATCH_MAX_BYTES,
    SOURCE_BATCH_MAX_ROWS, SourceIdentity, TableStats, TypedRowSource,
};
use crate::{ExecutionObservation, RowId};

mod layout;
pub(crate) use layout::StorageLayout;
mod header;
pub(crate) use header::StorageHeader;

mod posting;
use posting::PostingDefinition;

const LEGACY_STORAGE_FORMAT_VERSION: u32 = 1;
const CURSOR_STORAGE_FORMAT_VERSION: u32 = 3;
const SCALAR_STORAGE_FORMAT_VERSION: u32 = 4;
const LEGACY_BOUNDED_STORAGE_FORMAT_VERSION: u32 = 5;
pub(crate) const PRODUCTION_STORAGE_FORMAT_VERSION: u32 = 6;
const JOURNAL_STORAGE_FORMAT_VERSION: u32 = 7;
pub(crate) const MAP_STORAGE_FORMAT_VERSION: u32 = 8;
pub(crate) const MAP_JOURNAL_STORAGE_FORMAT_VERSION: u32 = 9;
pub(crate) const PARTIAL_STORAGE_FORMAT_VERSION: u32 = 10;
pub(crate) const PARTIAL_JOURNAL_STORAGE_FORMAT_VERSION: u32 = 11;
pub(crate) const REFERENCE_STORAGE_FORMAT_VERSION: u32 = 12;
pub(crate) const REFERENCE_JOURNAL_STORAGE_FORMAT_VERSION: u32 = 13;
pub(crate) const CAPABILITY_STORAGE_FORMAT_VERSION: u32 = 14;
const CATALOG_CODEC_VERSION: u16 = 2;
const SCALAR_CATALOG_CODEC_VERSION: u16 = 3;
const PRODUCTION_CATALOG_CODEC_VERSION: u16 = 4;
const MAP_CATALOG_CODEC_VERSION: u16 = 5;
const PARTIAL_CATALOG_CODEC_VERSION: u16 = 6;
const REFERENCE_CATALOG_CODEC_VERSION: u16 = 7;
const GENERATED_DEFAULT_CATALOG_CODEC_VERSION: u16 = 8;
const LEGACY_CATALOG_CODEC_VERSION: u16 = 1;
const INDEX_KEY_VERSION: u16 = 1;
const SCALAR_INDEX_KEY_VERSION: u16 = 2;
const PRODUCTION_INDEX_KEY_VERSION: u16 = crate::ordered_key::INDEX_KEY_CODEC_VERSION;
const MAP_INDEX_KEY_VERSION: u16 = crate::ordered_key::MAP_INDEX_KEY_CODEC_VERSION;
const MIGRATION_CODEC_VERSION: u16 = 1;
const RECEIPT_CODEC_VERSION: u16 = 1;
const PRODUCTION_RECEIPT_CODEC_VERSION: u16 = 2;
const MAP_RECEIPT_CODEC_VERSION: u16 = 3;
const MAINTENANCE_CODEC_VERSION: u16 = 1;
const JOURNAL_CODEC_VERSION: u16 = 1;
const GENERATION_KEY_CODEC_VERSION: u16 = 1;
const MAINTENANCE_EXECUTOR_VERSION: u16 = 1;
const MAINTENANCE_TARGET_BATCH_MAX_BYTES: usize = 32 * 1024 * 1024;
const MAINTENANCE_GENERATION_MAX_BYTES: u64 = 1024 * 1024 * 1024;
const MAINTENANCE_RECLAIM_MAX_ENTRIES: usize = 1_024;
const COMPACTION_PROOF_VERSION: u16 = 1;
const MAX_COMPACTION_PROOF_BYTES: u64 = 16 * 1024;
const COMPACTION_PROOF_DOMAIN: &[u8] = b"unionid-compaction-proof-v1\0";
// redb may reserve or release a bounded 64 KiB region while opening a database. The
// authenticated token and logical identity remain exact; this only avoids
// rejecting the same clean file because of that bounded allocator bookkeeping.
const COMPACTION_FILE_LENGTH_SLACK: u64 = 64 * 1024;
static COMPACTION_PROOF_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn default_storage_versions() -> StorageVersions {
    let layout = StorageLayout::partial();
    StorageVersions {
        format: layout.format,
        catalog_codec: layout.catalog,
        value_codec: layout.value,
        index_key_codec: layout.index,
        migration_codec: layout.migration,
        receipt_codec: layout.receipt,
        maintenance_codec: layout.maintenance,
        journal_codec: layout.journal,
        backup_codec: crate::backup::PARTIAL_BACKUP_FORMAT_VERSION,
    }
}

const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const CATALOG: TableDefinition<&[u8], &[u8]> = TableDefinition::new("catalog");
const ROWS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("rows");
const SECONDARY_INDEX: TableDefinition<&[u8], u8> = TableDefinition::new("secondary_index");
const MIGRATION_LEDGER: TableDefinition<u64, &[u8]> = TableDefinition::new("migration_ledger");
const IDEMPOTENCY_RECEIPTS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("idempotency_receipts");
const GENERATION_CATALOG: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("generation_catalog");
const GENERATION_ROWS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("generation_rows");
const GENERATION_INDEX: TableDefinition<&[u8], u8> = TableDefinition::new("generation_index");
const MAINTENANCE_GENERATION: TableDefinition<u64, &[u8]> =
    TableDefinition::new("maintenance_generation");
const BACKUP_CHAIN_STATE: TableDefinition<u8, &[u8]> = TableDefinition::new("backup_chain_state");
const BACKUP_JOURNAL: TableDefinition<&[u8], &[u8]> = TableDefinition::new("backup_journal");

const FORMAT_KEY: &str = "storage_format_version";
const STORAGE_HEADER_KEY: &str = "storage_header";
const LEGACY_COMPONENT_KEYS: [&str; 7] = [
    CATALOG_CODEC_KEY,
    VALUE_CODEC_KEY,
    INDEX_KEY_CODEC_KEY,
    MIGRATION_CODEC_KEY,
    RECEIPT_CODEC_KEY,
    MAINTENANCE_CODEC_KEY,
    JOURNAL_CODEC_KEY,
];
const CATALOG_CODEC_KEY: &str = "catalog_codec_version";
const VALUE_CODEC_KEY: &str = "value_codec_version";
const INDEX_KEY_CODEC_KEY: &str = "index_key_version";
const MIGRATION_CODEC_KEY: &str = "migration_codec_version";
const RECEIPT_CODEC_KEY: &str = "receipt_codec_version";
const MAINTENANCE_CODEC_KEY: &str = "maintenance_codec_version";
const JOURNAL_CODEC_KEY: &str = "backup_journal_codec_version";
const ACTIVE_GENERATION_KEY: &str = "active_generation";
const NEXT_GENERATION_ID_KEY: &str = "next_generation_id";
const SEQUENCE_KEY: &str = "commit_sequence";
const SCHEMA_REVISION_KEY: &str = "schema_revision";
const NEXT_CATALOG_ID_KEY: &str = "next_catalog_id";
const SCHEMA_HASH_KEY: &str = "schema_hash";
const CURSOR_INSTANCE_ID_KEY: &str = "cursor_instance_id";
const CURSOR_SECRET_KEY: &str = "cursor_secret";
const CATALOG_MAGIC: &[u8; 4] = b"UIDC";
const INDEX_MAGIC: &[u8; 4] = b"UIDI";
const MIGRATION_MAGIC: &[u8; 4] = b"UIDM";
const RECEIPT_MAGIC: &[u8; 4] = b"UIDR";
const GENERATION_KEY_MAGIC: &[u8; 4] = b"UIDG";
const MAINTENANCE_MAGIC: &[u8; 4] = b"UIDN";
const COMPACTION_TOKEN_KEY: &str = "compaction_proof_token";
const JOURNAL_STATE_MAGIC: &[u8; 4] = b"UIDS";
const JOURNAL_RECORD_MAGIC: &[u8; 4] = b"UIDJ";
const JOURNAL_COMMIT_DOMAIN: &[u8] = b"unionid-backup-journal-commit-v1\0";
const JOURNAL_STATE_KEY: u8 = 0;
const JOURNAL_CHAIN_ID_MAX_BYTES: usize = 256;

pub(crate) struct RedbStore {
    database: RedbDatabase,
    path: PathBuf,
    cache_size_bytes: Option<usize>,
    committed: DurableHead,
    compaction_token: Option<[u8; 32]>,
    restore_layout: Option<StorageLayout>,
    #[cfg(test)]
    header_commit_exit: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RedbCompaction {
    pub(crate) changed: bool,
    pub(crate) before_bytes: u64,
    pub(crate) after_bytes: u64,
}

#[derive(serde::Serialize)]
struct ArchiveMetaRecord {
    sequence: u64,
    schema_revision: u64,
    next_catalog_id: u64,
    schema_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactionProofPayload {
    database_id: String,
    sequence: u64,
    schema_revision: u64,
    schema_hash: String,
    storage: StorageVersions,
    compaction_token: String,
    file: CompactionFileIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactionFileIdentity {
    length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inode: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<u32>,
}

impl CompactionFileIdentity {
    fn matches(&self, actual: &Self) -> bool {
        self.length.abs_diff(actual.length) <= COMPACTION_FILE_LENGTH_SLACK
            && self.device == actual.device
            && self.inode == actual.inode
            && self.generation == actual.generation
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactionProofEnvelope {
    version: u16,
    payload: CompactionProofPayload,
    signature: String,
}

type RedbOpen = (
    RedbStore,
    Arc<Database>,
    ReceiptMap,
    Arc<dyn TypedRowSource>,
    StorageOpenProfile,
);
type BoundedViewLoad = (
    Arc<Database>,
    ReceiptMap,
    DurableHead,
    Arc<dyn TypedRowSource>,
    StorageOpenProfile,
);
type OwnedKeyBounds = (Bound<Vec<u8>>, Bound<Vec<u8>>);
type StoredCatalog = (Vec<DurableCatalogEntry>, BTreeMap<Vec<u8>, Vec<u8>>);

const SNAPSHOT_ROW_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

pub(crate) struct RedbReadSource {
    transaction: redb::ReadTransaction,
    metadata: Arc<Database>,
    generation: GenerationRef,
    index_version: u16,
    identity: SourceIdentity,
    cache: Mutex<SnapshotRowCache>,
}

#[derive(Default)]
struct SnapshotRowCache {
    entries: BTreeMap<(u64, RowId), CachedRow>,
    bytes: usize,
    clock: u64,
}

struct CachedRow {
    row: Arc<crate::model::Row>,
    bytes: usize,
    last_used: u64,
}

impl SnapshotRowCache {
    fn get(&mut self, key: (u64, RowId)) -> Option<Arc<crate::model::Row>> {
        let entry = self.entries.get_mut(&key)?;
        self.clock = self.clock.saturating_add(1);
        entry.last_used = self.clock;
        Some(entry.row.clone())
    }

    fn insert(&mut self, key: (u64, RowId), row: Arc<crate::model::Row>, bytes: usize) {
        if bytes > SNAPSHOT_ROW_CACHE_MAX_BYTES {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous.bytes);
        }
        while self.bytes.saturating_add(bytes) > SNAPSHOT_ROW_CACHE_MAX_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CachedRow {
                row,
                bytes,
                last_used: self.clock,
            },
        );
        debug_assert!(self.bytes <= SNAPSHOT_ROW_CACHE_MAX_BYTES);
    }
}

impl RedbReadSource {
    fn new(
        transaction: redb::ReadTransaction,
        metadata: Arc<Database>,
        generation: GenerationRef,
        index_version: u16,
    ) -> Self {
        let identity = SourceIdentity {
            database_instance: metadata.durable_meta().cursor_instance_id,
            generation: generation.encoded(),
            sequence: metadata.sequence,
            schema_hash: metadata.schema_info().hash,
        };
        Self {
            transaction,
            metadata,
            generation,
            index_version,
            identity,
            cache: Mutex::new(SnapshotRowCache::default()),
        }
    }

    fn physical_key(&self, logical: &[u8]) -> Result<Vec<u8>> {
        match self.generation {
            GenerationRef::Legacy0 => Ok(logical.to_vec()),
            GenerationRef::Generated(generation) => encode_generation_key(generation, logical),
        }
    }

    fn logical_key<'a>(&self, physical: &'a [u8]) -> Result<&'a [u8]> {
        match self.generation {
            GenerationRef::Legacy0 => Ok(physical),
            GenerationRef::Generated(generation) => decode_generation_key(physical, generation),
        }
    }

    fn physical_bound(&self, bound: Bound<Vec<u8>>) -> Result<Bound<Vec<u8>>> {
        match bound {
            Bound::Included(key) => Ok(Bound::Included(self.physical_key(&key)?)),
            Bound::Excluded(key) => Ok(Bound::Excluded(self.physical_key(&key)?)),
            Bound::Unbounded => Ok(Bound::Unbounded),
        }
    }
}

struct RedbRowCursor<'a> {
    source: &'a RedbReadSource,
    table: String,
    table_id: u64,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    done: bool,
}

struct RedbIndexCursor<'a> {
    source: &'a RedbReadSource,
    index_id: u64,
    component_count: u8,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    reverse: bool,
    reverse_group: Option<ReverseIndexGroup>,
    remaining: Option<usize>,
    done: bool,
}

struct ReverseIndexGroup {
    before: Vec<u8>,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
}

impl TypedRowSource for RedbReadSource {
    fn reference_source_exists(
        &self,
        reference_id: u64,
        key: &[u8],
        excluded: &BTreeSet<u64>,
        control: Option<&crate::control::ExecutionControl>,
    ) -> Result<bool> {
        check_source_control(control)?;
        let component_count = self.metadata.reference_component_count(reference_id)?;
        let bounds = (Bound::Included(key.to_vec()), Bound::Included(key.to_vec()));
        let (lower, upper) =
            durable_index_bounds(reference_id, component_count, &bounds, self.index_version)?;
        let mut cursor = RedbIndexCursor {
            source: self,
            index_id: reference_id,
            component_count,
            lower: self.physical_bound(lower)?,
            upper: self.physical_bound(upper)?,
            reverse: false,
            reverse_group: None,
            remaining: None,
            done: false,
        };
        while let Some(hits) = cursor.next_batch(control)? {
            if hits.iter().any(|hit| !excluded.contains(&hit.row_id)) {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn snapshot_identity(&self) -> SourceIdentity {
        self.identity.clone()
    }

    fn table_stats(&self, table: &str) -> Result<TableStats> {
        let (_, next_row_id, _) = self.metadata.source_table_info(table)?;
        Ok(TableStats {
            // Legacy0 and the initial format-6 envelope have no persisted
            // live-row cardinality. The monotonic allocation cursor remains
            // a safe upper bound until maintenance manifests publish exact
            // generation statistics.
            rows: usize::try_from(next_row_id).unwrap_or(usize::MAX),
            rows_exact: false,
            next_row_id,
        })
    }

    fn has_index(&self, table: &str, shape: &str) -> bool {
        self.metadata.source_has_index(table, shape)
    }

    fn estimate_index_span(
        &self,
        table: &str,
        _shape: &str,
        _bounds: &EncodedIndexBounds,
    ) -> Result<usize> {
        // Exact active-generation span cardinality requires walking the durable range.
        // Explain must remain decode-free, so use the allocation upper bound.
        Ok(self.table_stats(table)?.rows)
    }

    fn get_row(
        &self,
        table: &str,
        row_id: RowId,
        control: Option<&crate::control::ExecutionControl>,
        observation: &mut ExecutionObservation,
    ) -> Result<Option<Arc<crate::model::Row>>> {
        check_source_control(control)?;
        let (table_id, _, _) = self.metadata.source_table_info(table)?;
        let cache_key = (table_id, row_id);
        if let Some(row) = self
            .cache
            .lock()
            .map_err(|_| Error::new("E_STORAGE", "snapshot row cache lock is poisoned"))?
            .get(cache_key)
        {
            observation.row_cache_hits = observation.row_cache_hits.saturating_add(1);
            return Ok(Some(row));
        }
        observation.row_cache_misses = observation.row_cache_misses.saturating_add(1);
        let key = self.physical_key(&encode_row_key(table_id, row_id))?;
        let bytes = match self.generation {
            GenerationRef::Legacy0 => {
                let rows = self
                    .transaction
                    .open_table(ROWS)
                    .map_err(|error| storage_error("open rows table", error))?;
                rows.get(key.as_slice())
                    .map_err(|error| storage_error("read durable row", error))?
                    .map(|value| value.value().to_vec())
            }
            GenerationRef::Generated(_) => {
                let rows = self
                    .transaction
                    .open_table(GENERATION_ROWS)
                    .map_err(|error| storage_error("open generation rows table", error))?;
                rows.get(key.as_slice())
                    .map_err(|error| storage_error("read durable generation row", error))?
                    .map(|value| value.value().to_vec())
            }
        };
        let Some(bytes) = bytes else {
            return Err(Error::new(
                "E_STORAGE",
                "durable index references a missing row",
            ));
        };
        check_source_control(control)?;
        let row = self.metadata.decode_source_row(table, row_id, &bytes)?;
        observation.rows_decoded = observation.rows_decoded.saturating_add(1);
        let cache_bytes = self.metadata.source_row_cache_size(&row, bytes.len())?;
        self.cache
            .lock()
            .map_err(|_| Error::new("E_STORAGE", "snapshot row cache lock is poisoned"))?
            .insert(cache_key, row.clone(), cache_bytes);
        Ok(Some(row))
    }

    fn scan_rows<'a>(&'a self, table: &str) -> Result<Box<dyn RowBatchCursor + 'a>> {
        let (table_id, _, _) = self.metadata.source_table_info(table)?;
        let lower = self.physical_bound(Bound::Included(encode_row_key(table_id, 0)))?;
        let upper = self.physical_bound(Bound::Included(encode_row_key(table_id, u64::MAX)))?;
        Ok(Box::new(RedbRowCursor {
            source: self,
            table: table.to_owned(),
            table_id,
            lower,
            upper,
            done: false,
        }))
    }

    fn scan_index<'a>(
        &'a self,
        table: &str,
        shape: &str,
        bounds: &EncodedIndexBounds,
        reverse: bool,
        read_limit: Option<usize>,
    ) -> Result<Box<dyn IndexHitCursor + 'a>> {
        let (index_id, component_count) = self.metadata.source_index_info(table, shape)?;
        let (lower, upper) =
            durable_index_bounds(index_id, component_count, bounds, self.index_version)?;
        let lower = self.physical_bound(lower)?;
        let upper = self.physical_bound(upper)?;
        Ok(Box::new(RedbIndexCursor {
            source: self,
            index_id,
            component_count,
            lower,
            upper,
            reverse,
            reverse_group: None,
            remaining: read_limit,
            done: read_limit == Some(0),
        }))
    }
}

impl RowBatchCursor for RedbRowCursor<'_> {
    fn next_batch(
        &mut self,
        control: Option<&crate::control::ExecutionControl>,
        observation: &mut ExecutionObservation,
    ) -> Result<Option<RowBatch>> {
        check_source_control(control)?;
        if self.done {
            return Ok(None);
        }
        match self.source.generation {
            GenerationRef::Legacy0 => {
                let table = self
                    .source
                    .transaction
                    .open_table(ROWS)
                    .map_err(|error| storage_error("open rows table", error))?;
                self.next_batch_from(&table, control, observation)
            }
            GenerationRef::Generated(_) => {
                let table = self
                    .source
                    .transaction
                    .open_table(GENERATION_ROWS)
                    .map_err(|error| storage_error("open generation rows table", error))?;
                self.next_batch_from(&table, control, observation)
            }
        }
    }
}

impl RedbRowCursor<'_> {
    fn next_batch_from(
        &mut self,
        table: &impl ReadableTable<&'static [u8], &'static [u8]>,
        control: Option<&crate::control::ExecutionControl>,
        observation: &mut ExecutionObservation,
    ) -> Result<Option<RowBatch>> {
        let bounds = (borrowed_bound(&self.lower), borrowed_bound(&self.upper));
        let range = table
            .range::<&[u8]>(bounds)
            .map_err(|error| storage_error("scan durable rows", error))?;
        let mut rows = Vec::with_capacity(SOURCE_BATCH_MAX_ROWS);
        let mut encoded_bytes = 0_usize;
        let mut reached_end = true;
        for entry in range {
            check_source_control(control)?;
            let (key, value) =
                entry.map_err(|error| storage_error("read durable row range", error))?;
            let physical_key = key.value();
            let value = value.value();
            let key = self.source.logical_key(physical_key)?;
            let (table_id, row_id) = decode_row_key(key)?;
            if table_id != self.table_id {
                return Err(Error::new(
                    "E_STORAGE",
                    "durable row range crossed its table boundary",
                ));
            }
            if !rows.is_empty()
                && (rows.len() == SOURCE_BATCH_MAX_ROWS
                    || encoded_bytes.saturating_add(value.len()) > SOURCE_BATCH_MAX_BYTES)
            {
                reached_end = false;
                break;
            }
            let row = self
                .source
                .metadata
                .decode_source_row(&self.table, row_id, value)?;
            encoded_bytes = encoded_bytes.saturating_add(value.len());
            rows.push(row);
            self.lower = Bound::Excluded(physical_key.to_vec());
            if rows.len() == SOURCE_BATCH_MAX_ROWS {
                reached_end = false;
                break;
            }
        }
        self.done = reached_end;
        if rows.is_empty() {
            self.done = true;
            return Ok(None);
        }
        observation.rows_decoded = observation.rows_decoded.saturating_add(rows.len());
        observation.batches = observation.batches.saturating_add(1);
        observation.observe_working_bytes(encoded_bytes);
        Ok(Some(RowBatch {
            rows,
            encoded_bytes,
        }))
    }
}

impl IndexHitCursor for RedbIndexCursor<'_> {
    fn next_batch(
        &mut self,
        control: Option<&crate::control::ExecutionControl>,
    ) -> Result<Option<Vec<IndexHit>>> {
        check_source_control(control)?;
        if self.done || self.remaining == Some(0) {
            return Ok(None);
        }
        if self.reverse {
            return self.next_reverse_batch(control);
        }
        match self.source.generation {
            GenerationRef::Legacy0 => {
                let table = self
                    .source
                    .transaction
                    .open_table(SECONDARY_INDEX)
                    .map_err(|error| storage_error("open secondary index table", error))?;
                self.next_forward_batch_from(&table, control)
            }
            GenerationRef::Generated(_) => {
                let table = self
                    .source
                    .transaction
                    .open_table(GENERATION_INDEX)
                    .map_err(|error| storage_error("open generation index table", error))?;
                self.next_forward_batch_from(&table, control)
            }
        }
    }
}

impl RedbIndexCursor<'_> {
    fn next_forward_batch_from(
        &mut self,
        table: &impl ReadableTable<&'static [u8], u8>,
        control: Option<&crate::control::ExecutionControl>,
    ) -> Result<Option<Vec<IndexHit>>> {
        let bounds = (borrowed_bound(&self.lower), borrowed_bound(&self.upper));
        let mut range = table
            .range::<&[u8]>(bounds)
            .map_err(|error| storage_error("scan durable secondary index", error))?;
        let mut hits = Vec::with_capacity(SOURCE_BATCH_MAX_ROWS);
        let mut encoded_bytes = 0_usize;
        let mut reached_end = true;
        loop {
            let Some(entry) = range.next() else {
                break;
            };
            check_source_control(control)?;
            let (key, _) =
                entry.map_err(|error| storage_error("read durable index range", error))?;
            let physical_key = key.value();
            if !hits.is_empty()
                && (hits.len() == SOURCE_BATCH_MAX_ROWS
                    || encoded_bytes.saturating_add(physical_key.len()) > SOURCE_BATCH_MAX_BYTES)
            {
                reached_end = false;
                break;
            }
            let key = self.source.logical_key(physical_key)?;
            let hit = decode_durable_index_hit(
                key,
                self.index_id,
                self.component_count,
                self.source.index_version,
            )?;
            encoded_bytes = encoded_bytes.saturating_add(physical_key.len());
            hits.push(hit);
            self.lower = Bound::Excluded(physical_key.to_vec());
            if let Some(remaining) = &mut self.remaining {
                *remaining = remaining.saturating_sub(1);
                if *remaining == 0 {
                    self.done = true;
                    break;
                }
            }
            if hits.len() == SOURCE_BATCH_MAX_ROWS {
                reached_end = false;
                break;
            }
        }
        self.done |= reached_end;
        if hits.is_empty() {
            self.done = true;
            Ok(None)
        } else {
            Ok(Some(hits))
        }
    }
}

impl RedbIndexCursor<'_> {
    fn next_reverse_batch(
        &mut self,
        control: Option<&crate::control::ExecutionControl>,
    ) -> Result<Option<Vec<IndexHit>>> {
        let mut hits = Vec::with_capacity(SOURCE_BATCH_MAX_ROWS);
        let mut encoded_bytes = 0_usize;
        while hits.len() < SOURCE_BATCH_MAX_ROWS && self.remaining != Some(0) {
            check_source_control(control)?;
            if self.reverse_group.is_none() {
                let bounds = (borrowed_bound(&self.lower), borrowed_bound(&self.upper));
                let Some(physical_key) = self.last_key(bounds)? else {
                    self.done = true;
                    break;
                };
                let key = self.source.logical_key(&physical_key)?;
                let hit = decode_durable_index_hit(
                    key,
                    self.index_id,
                    self.component_count,
                    self.source.index_version,
                )?;
                let mut before = durable_index_prefix_version(
                    self.index_id,
                    self.component_count,
                    self.source.index_version,
                );
                before.extend_from_slice(&hit.boundary);
                let mut first = before.clone();
                first.extend_from_slice(&0_u64.to_be_bytes());
                let mut last = before.clone();
                last.extend_from_slice(&u64::MAX.to_be_bytes());
                self.reverse_group = Some(ReverseIndexGroup {
                    before: self.source.physical_key(&before)?,
                    lower: self.source.physical_bound(Bound::Included(first))?,
                    upper: self.source.physical_bound(Bound::Included(last))?,
                });
            }

            let (group_lower, group_upper, group_before) = {
                let group = self
                    .reverse_group
                    .as_ref()
                    .expect("reverse index group was initialized");
                (
                    group.lower.clone(),
                    group.upper.clone(),
                    group.before.clone(),
                )
            };
            let bounds = (borrowed_bound(&group_lower), borrowed_bound(&group_upper));
            let Some(physical_key) = self.first_key(bounds)? else {
                self.upper = Bound::Excluded(group_before);
                self.reverse_group = None;
                continue;
            };
            if !hits.is_empty()
                && encoded_bytes.saturating_add(physical_key.len()) > SOURCE_BATCH_MAX_BYTES
            {
                break;
            }
            let key = self.source.logical_key(&physical_key)?;
            let hit = decode_durable_index_hit(
                key,
                self.index_id,
                self.component_count,
                self.source.index_version,
            )?;
            encoded_bytes = encoded_bytes.saturating_add(physical_key.len());
            hits.push(hit);
            self.reverse_group
                .as_mut()
                .expect("reverse index group was initialized")
                .lower = Bound::Excluded(physical_key);
            if let Some(remaining) = &mut self.remaining {
                *remaining = remaining.saturating_sub(1);
            }
        }
        if hits.is_empty() {
            self.done = true;
            Ok(None)
        } else {
            Ok(Some(hits))
        }
    }

    fn last_key(&self, bounds: (Bound<&[u8]>, Bound<&[u8]>)) -> Result<Option<Vec<u8>>> {
        match self.source.generation {
            GenerationRef::Legacy0 => {
                let table = self
                    .source
                    .transaction
                    .open_table(SECONDARY_INDEX)
                    .map_err(|error| storage_error("open secondary index table", error))?;
                let mut range = table
                    .range::<&[u8]>(bounds)
                    .map_err(|error| storage_error("scan durable secondary index", error))?;
                range
                    .next_back()
                    .transpose()
                    .map_err(|error| storage_error("read durable index range", error))
                    .map(|entry| entry.map(|(key, _)| key.value().to_vec()))
            }
            GenerationRef::Generated(_) => {
                let table = self
                    .source
                    .transaction
                    .open_table(GENERATION_INDEX)
                    .map_err(|error| storage_error("open generation index table", error))?;
                let mut range = table
                    .range::<&[u8]>(bounds)
                    .map_err(|error| storage_error("scan generation index", error))?;
                range
                    .next_back()
                    .transpose()
                    .map_err(|error| storage_error("read generation index range", error))
                    .map(|entry| entry.map(|(key, _)| key.value().to_vec()))
            }
        }
    }

    fn first_key(&self, bounds: (Bound<&[u8]>, Bound<&[u8]>)) -> Result<Option<Vec<u8>>> {
        match self.source.generation {
            GenerationRef::Legacy0 => {
                let table = self
                    .source
                    .transaction
                    .open_table(SECONDARY_INDEX)
                    .map_err(|error| storage_error("open secondary index table", error))?;
                let mut range = table
                    .range::<&[u8]>(bounds)
                    .map_err(|error| storage_error("scan durable secondary index group", error))?;
                range
                    .next()
                    .transpose()
                    .map_err(|error| storage_error("read durable index range", error))
                    .map(|entry| entry.map(|(key, _)| key.value().to_vec()))
            }
            GenerationRef::Generated(_) => {
                let table = self
                    .source
                    .transaction
                    .open_table(GENERATION_INDEX)
                    .map_err(|error| storage_error("open generation index table", error))?;
                let mut range = table
                    .range::<&[u8]>(bounds)
                    .map_err(|error| storage_error("scan generation index group", error))?;
                range
                    .next()
                    .transpose()
                    .map_err(|error| storage_error("read generation index range", error))
                    .map(|entry| entry.map(|(key, _)| key.value().to_vec()))
            }
        }
    }
}

fn check_source_control(control: Option<&crate::control::ExecutionControl>) -> Result<()> {
    control.map_or(Ok(()), crate::control::ExecutionControl::checkpoint)
}

fn durable_index_prefix_version(index_id: u64, component_count: u8, version: u16) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(15);
    prefix.extend_from_slice(INDEX_MAGIC);
    prefix.extend_from_slice(&version.to_be_bytes());
    prefix.extend_from_slice(&index_id.to_be_bytes());
    prefix.push(component_count);
    prefix
}

fn durable_index_bound(prefix: &[u8], bound: &Bound<Vec<u8>>, lower: bool) -> Bound<Vec<u8>> {
    match bound {
        Bound::Included(tuple) => {
            let mut key = prefix.to_vec();
            key.extend_from_slice(tuple);
            let row_id = if lower { 0_u64 } else { u64::MAX };
            key.extend_from_slice(&row_id.to_be_bytes());
            Bound::Included(key)
        }
        Bound::Excluded(tuple) => {
            let mut key = prefix.to_vec();
            key.extend_from_slice(tuple);
            let row_id = if lower { u64::MAX } else { 0_u64 };
            key.extend_from_slice(&row_id.to_be_bytes());
            Bound::Excluded(key)
        }
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn borrowed_bound(bound: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match bound {
        Bound::Included(value) => Bound::Included(value.as_slice()),
        Bound::Excluded(value) => Bound::Excluded(value.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn durable_index_bounds(
    index_id: u64,
    component_count: u8,
    bounds: &EncodedIndexBounds,
    version: u16,
) -> Result<EncodedIndexBounds> {
    let prefix = durable_index_prefix_version(index_id, component_count, version);
    let lower = match &bounds.0 {
        Bound::Unbounded => Bound::Included(prefix.clone()),
        bound => durable_index_bound(&prefix, bound, true),
    };
    let upper = match &bounds.1 {
        Bound::Unbounded => prefix_successor_bytes(&prefix)
            .map(Bound::Excluded)
            .unwrap_or(Bound::Unbounded),
        bound => durable_index_bound(&prefix, bound, false),
    };
    Ok((lower, upper))
}

fn prefix_successor_bytes(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut next = prefix.to_vec();
    while next.last() == Some(&u8::MAX) {
        next.pop();
    }
    let last = next.last_mut()?;
    *last = last.saturating_add(1);
    Some(next)
}

fn decode_durable_index_hit(
    key: &[u8],
    index_id: u64,
    component_count: u8,
    version: u16,
) -> Result<IndexHit> {
    validate_index_key(key, version)?;
    if key.len() < 23
        || u64::from_be_bytes(key[6..14].try_into().unwrap()) != index_id
        || key[14] != component_count
    {
        return Err(Error::new(
            "E_STORAGE",
            "durable secondary index key does not match its catalog definition",
        ));
    }
    let row_start = key.len() - 8;
    Ok(IndexHit {
        boundary: key[15..row_start].to_vec(),
        row_id: u64::from_be_bytes(key[row_start..].try_into().unwrap()),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum GenerationRef {
    Legacy0,
    Generated(u64),
}

impl GenerationRef {
    fn encoded(self) -> u64 {
        match self {
            Self::Legacy0 => 0,
            Self::Generated(id) => id,
        }
    }

    fn from_encoded(value: u64) -> Self {
        if value == 0 {
            Self::Legacy0
        } else {
            Self::Generated(value)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GenerationState {
    active: GenerationRef,
    next_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MaintenanceState {
    Building,
    Ready,
    Aborting,
    Reclaimable,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct MaintenanceManifest {
    state: MaintenanceState,
    source: GenerationRef,
    target: GenerationRef,
    #[serde(default)]
    database_instance: [u8; 16],
    #[serde(default)]
    migration_id: String,
    #[serde(default)]
    migration_parent: Option<String>,
    #[serde(default)]
    migration_checksum: String,
    #[serde(default)]
    source_schema_revision: u64,
    #[serde(default)]
    source_schema_hash: String,
    #[serde(default)]
    source_sequence: u64,
    #[serde(default)]
    target_schema_revision: u64,
    #[serde(default)]
    target_schema_hash: String,
    #[serde(default)]
    target_catalog_digest: String,
    #[serde(default)]
    checkpoint: Option<(u64, RowId)>,
    #[serde(default)]
    source_rows_seen: u64,
    #[serde(default)]
    target_rows_written: u64,
    #[serde(default)]
    index_entries_written: u64,
    #[serde(default)]
    logical_bytes: u64,
    #[serde(default)]
    rolling_digest: String,
    #[serde(default)]
    executor_version: u16,
    #[serde(default)]
    created_at_unix_ms: u64,
    #[serde(default)]
    updated_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaintenanceInfo {
    pub(crate) state: MaintenanceState,
    pub(crate) source_generation: u64,
    pub(crate) target_generation: u64,
    pub(crate) migration_id: String,
    pub(crate) migration_checksum: String,
    pub(crate) source_schema_revision: u64,
    pub(crate) source_schema_hash: String,
    pub(crate) source_sequence: u64,
    pub(crate) target_schema_revision: u64,
    pub(crate) target_schema_hash: String,
    pub(crate) checkpoint: Option<(u64, RowId)>,
    pub(crate) source_rows_seen: u64,
    pub(crate) target_rows_written: u64,
    pub(crate) index_entries_written: u64,
    pub(crate) logical_bytes: u64,
    pub(crate) updated_at_unix_ms: u64,
}

impl MaintenanceInfo {
    fn from_manifest(manifest: &MaintenanceManifest) -> Self {
        Self {
            state: manifest.state,
            source_generation: manifest.source.encoded(),
            target_generation: manifest.target.encoded(),
            migration_id: manifest.migration_id.clone(),
            migration_checksum: manifest.migration_checksum.clone(),
            source_schema_revision: manifest.source_schema_revision,
            source_schema_hash: manifest.source_schema_hash.clone(),
            source_sequence: manifest.source_sequence,
            target_schema_revision: manifest.target_schema_revision,
            target_schema_hash: manifest.target_schema_hash.clone(),
            checkpoint: manifest.checkpoint,
            source_rows_seen: manifest.source_rows_seen,
            target_rows_written: manifest.target_rows_written,
            index_entries_written: manifest.index_entries_written,
            logical_bytes: manifest.logical_bytes,
            updated_at_unix_ms: manifest.updated_at_unix_ms,
        }
    }
}

impl GenerationState {
    const fn legacy() -> Self {
        Self {
            active: GenerationRef::Legacy0,
            next_id: 1,
        }
    }

    const fn initial() -> Self {
        Self {
            active: GenerationRef::Generated(1),
            next_id: 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalState {
    version: u16,
    chain_id: String,
    baseline_sequence: u64,
    exported_sequence: u64,
    exported_checksum: String,
    head_checksum: String,
    first_retained_sequence: Option<u64>,
    last_retained_sequence: Option<u64>,
    commit_count: u64,
    expanded_bytes: u64,
    max_commits: u64,
    max_bytes: u64,
}

impl JournalState {
    fn status(
        &self,
        storage_format: u32,
        head_sequence: u64,
    ) -> crate::backup::incremental::BackupJournalStatus {
        crate::backup::incremental::BackupJournalStatus {
            version: crate::backup::incremental::BACKUP_JOURNAL_STATUS_VERSION,
            storage_format,
            state: crate::backup::incremental::BackupJournalState::Active,
            chain_id: Some(self.chain_id.clone()),
            baseline_sequence: Some(self.baseline_sequence),
            exported_sequence: Some(self.exported_sequence),
            exported_checksum: Some(self.exported_checksum.clone()),
            head_sequence,
            first_retained_sequence: self.first_retained_sequence,
            last_retained_sequence: self.last_retained_sequence,
            commit_count: self.commit_count,
            expanded_bytes: self.expanded_bytes,
            max_commits: self.max_commits,
            max_bytes: self.max_bytes,
            head_checksum: Some(self.head_checksum.clone()),
        }
    }
}

#[derive(Debug)]
struct JournalAppend {
    state: JournalState,
    records: Vec<(Vec<u8>, Vec<u8>)>,
    encoded_bytes: u64,
}

#[derive(Debug, Clone)]
struct DurableHead {
    layout: StorageLayout,
    meta: DurableMeta,
    catalog_canonical: bool,
    generation: GenerationState,
    journal: Option<JournalState>,
}

impl DurableHead {
    fn from_prepared(state: &PreparedState) -> Self {
        Self {
            layout: state.layout,
            meta: state.meta.clone(),
            catalog_canonical: state.catalog.values().all(|value| {
                value
                    .get(4..6)
                    .and_then(|version| version.try_into().ok())
                    .map(u16::from_be_bytes)
                    == Some(state.layout.catalog)
            }),
            generation: state.generation,
            journal: state.journal.clone(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum CommitFailure {
    Definite(Error),
    Uncertain(Error),
}

#[derive(Debug, Clone, Default)]
struct TransactionProfile {
    apply_micros: u64,
    sync_micros: u64,
    journal: Option<JournalState>,
    journal_micros: u64,
    journal_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct DeltaCounts {
    catalog_changes: usize,
    row_changes: usize,
    index_changes: usize,
    migration_changes: usize,
    receipt_changes: usize,
    encoded_change_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UpgradeResult {
    pub(crate) previous_format: u32,
    pub(crate) format: u32,
    pub(crate) changed: bool,
}

impl CommitFailure {
    fn definite(context: &str, error: impl std::fmt::Display) -> Self {
        Self::Definite(storage_error(context, error))
    }

    fn uncertain(context: &str, error: impl std::fmt::Display) -> Self {
        Self::Uncertain(storage_error(context, error))
    }

    fn into_error(self) -> Error {
        match self {
            Self::Definite(error) | Self::Uncertain(error) => error,
        }
    }
}

fn open_redb_database(
    path: &Path,
    cache_size_bytes: Option<usize>,
) -> std::result::Result<RedbDatabase, redb::DatabaseError> {
    match cache_size_bytes {
        Some(bytes) => {
            let mut builder = RedbDatabase::builder();
            builder.set_cache_size(bytes);
            builder.create(path)
        }
        None => RedbDatabase::create(path),
    }
}

impl RedbStore {
    #[cfg(test)]
    pub(crate) fn open(path: impl Into<PathBuf>) -> Result<RedbOpen> {
        Self::open_with_cache_size(path, None)
    }

    pub(crate) fn open_with_cache_size(
        path: impl Into<PathBuf>,
        cache_size_bytes: Option<usize>,
    ) -> Result<RedbOpen> {
        let total_started = Instant::now();
        let path = resolve_path(path.into())?;
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|error| {
                Error::new("E_IO", format!("create database directory: {error}"))
            })?;
        }
        let fresh = std::fs::metadata(&path).map_or(true, |metadata| metadata.len() == 0);
        let redb_started = Instant::now();
        let database = open_redb_database(&path, cache_size_bytes).map_err(open_error)?;
        let path = std::fs::canonicalize(&path)
            .map_err(|error| Error::new("E_IO", format!("resolve opened database: {error}")))?;
        let redb_open_micros = elapsed_micros(redb_started);
        let empty = Database::default();
        let initial = PreparedState::new(&empty, &ReceiptMap::new(), StorageLayout::partial())?;
        let mut store = Self {
            database,
            path,
            cache_size_bytes,
            committed: DurableHead::from_prepared(&initial),
            compaction_token: None,
            restore_layout: None,
            #[cfg(test)]
            header_commit_exit: None,
        };
        let bootstrap_started = Instant::now();
        if fresh {
            let mut bootstrap = PreparedDelta::between(&initial, &initial);
            bootstrap.expected_meta = None;
            store
                .commit_prepared(&bootstrap)
                .map_err(CommitFailure::into_error)?;
        }
        let bootstrap_micros = if fresh {
            elapsed_micros(bootstrap_started)
        } else {
            0
        };
        let layout = store.current_layout()?;
        store.compaction_token = store.read_compaction_token()?;
        if layout.supports_bounded_reads() {
            let (loaded, receipts, committed, source, mut profile) = store.load_bounded_view()?;
            store.committed = committed;
            profile.total_micros = elapsed_micros(total_started);
            profile.redb_open_micros = redb_open_micros;
            profile.bootstrap_micros = bootstrap_micros;
            profile.fresh = fresh;
            return Ok((store, loaded, receipts, source, profile));
        }
        let (loaded, receipts, committed, mut profile) = store.load()?;
        let needs_cursor_upgrade = !committed.layout.supports_cursor_identity();
        store.committed = DurableHead::from_prepared(&committed);
        if needs_cursor_upgrade {
            store.committed.layout = StorageLayout::legacy(CURSOR_STORAGE_FORMAT_VERSION);
            store
                .commit(&loaded, &loaded, &receipts)
                .map_err(CommitFailure::into_error)?;
        }
        profile.total_micros = elapsed_micros(total_started);
        profile.redb_open_micros = redb_open_micros;
        profile.bootstrap_micros = bootstrap_micros;
        profile.fresh = fresh;
        profile.cursor_upgrade = needs_cursor_upgrade;
        let loaded = Arc::new(loaded);
        let source: Arc<dyn TypedRowSource> = loaded.clone();
        Ok((store, loaded, receipts, source, profile))
    }

    fn current_layout(&self) -> Result<StorageLayout> {
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin redb read transaction", error))?;
        let table = transaction
            .open_table(META)
            .map_err(|error| storage_error("open meta table", error))?;
        read_meta(&table).map(|(_, layout, _)| layout)
    }

    pub(crate) fn supports_production_scalars(&self) -> bool {
        self.write_layout().supports_production_scalars()
    }

    // A fresh restore validates its candidate against the requested header,
    // while the bootstrap layout remains committed until the atomic import.
    fn write_layout(&self) -> StorageLayout {
        self.restore_layout.unwrap_or(self.committed.layout)
    }

    pub(crate) fn supports_bounded_row_mutation(&self) -> bool {
        self.committed.layout.supports_bounded_reads() && self.committed.catalog_canonical
    }

    pub(crate) fn compaction_fast_no_op(&self, database: &Database) -> Option<RedbCompaction> {
        let proof = read_compaction_proof(&compaction_proof_path(&self.path))?;
        let expected = compaction_proof_payload_with_file(
            database,
            self.versions(),
            self.compaction_token?,
            compaction_file_identity(&self.path).ok()?,
        );
        if proof.version != COMPACTION_PROOF_VERSION
            || proof.payload.database_id != expected.database_id
            || proof.payload.sequence != expected.sequence
            || proof.payload.schema_revision != expected.schema_revision
            || proof.payload.schema_hash != expected.schema_hash
            || proof.payload.storage != expected.storage
            || proof.payload.compaction_token != expected.compaction_token
            || !proof.payload.file.matches(&expected.file)
            || !verify_compaction_proof(database, &proof.payload, &proof.signature)
        {
            return None;
        }
        let bytes = std::fs::metadata(&self.path).ok()?.len();
        Some(RedbCompaction {
            changed: false,
            before_bytes: bytes,
            after_bytes: bytes,
        })
    }

    pub(crate) fn publish_compaction_proof(&self, database: &Database) -> Result<()> {
        let file = compaction_file_identity(&self.path)?;
        let token = self
            .compaction_token
            .ok_or_else(|| Error::new("E_STORAGE", "compaction did not persist a proof token"))?;
        let payload = compaction_proof_payload_with_file(database, self.versions(), token, file);
        let signature = sign_compaction_proof(database, &payload)?;
        let envelope = CompactionProofEnvelope {
            version: COMPACTION_PROOF_VERSION,
            payload,
            signature,
        };
        write_compaction_proof(&compaction_proof_path(&self.path), &envelope)
    }

    fn invalidate_compaction_proof(&self) -> Result<()> {
        let path = compaction_proof_path(&self.path);
        match std::fs::remove_file(&path) {
            Ok(()) => sync_parent_directory(&path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Error::new(
                "E_IO",
                format!("remove stale compaction proof: {error}"),
            )),
        }
    }

    pub(crate) fn compact(&mut self) -> std::result::Result<RedbCompaction, CommitFailure> {
        self.rotate_compaction_token()?;
        let before_bytes = std::fs::metadata(&self.path)
            .map_err(|error| {
                CommitFailure::Definite(Error::new(
                    "E_IO",
                    format!("read database size before compaction: {error}"),
                ))
            })?
            .len();
        self.database.compact().map_err(|error| match error {
            RedbCompactionError::PersistentSavepointExists
            | RedbCompactionError::EphemeralSavepointExists
            | RedbCompactionError::TransactionInProgress => CommitFailure::Definite(Error::new(
                "E_BUSY",
                format!("database compaction requires exclusive access: {error}"),
            )),
            RedbCompactionError::Storage(_) => CommitFailure::Uncertain(storage_error(
                "compact redb database; reopen and run an integrity check before retrying",
                error,
            )),
            _ => CommitFailure::Uncertain(storage_error(
                "compact redb database; its result is unknown",
                error,
            )),
        })?;
        // Native compaction returns before redb has persisted a region-consistent
        // layout. Reopen the same path so the repair that the next open would
        // otherwise run happens inside this maintenance operation, then read the
        // settled file size. redb may round the file up to its region boundary,
        // so only an actually smaller file counts as changed; a run that leaves
        // the durable size unchanged is a valid no-op.
        let after_bytes = self.reopen_after_compaction()?;
        Ok(RedbCompaction {
            changed: before_bytes > after_bytes,
            before_bytes,
            after_bytes,
        })
    }

    fn reopen_after_compaction(&mut self) -> std::result::Result<u64, CommitFailure> {
        let placeholder = RedbDatabase::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(|error| {
                CommitFailure::Uncertain(storage_error(
                    "create compaction reopen placeholder",
                    error,
                ))
            })?;
        let compacted = std::mem::replace(&mut self.database, placeholder);
        drop(compacted);
        let closed_identity =
            compaction_file_identity(&self.path).map_err(CommitFailure::Uncertain)?;
        if closed_identity.length == 0 {
            return Err(CommitFailure::Uncertain(Error::new(
                "E_STORAGE",
                "database disappeared during compaction; reopen and run an integrity check",
            )));
        }
        self.database = open_redb_database(&self.path, self.cache_size_bytes).map_err(|error| {
            CommitFailure::Uncertain(storage_error(
                "reopen redb database after compaction",
                error,
            ))
        })?;
        let after_bytes = std::fs::metadata(&self.path)
            .map_err(|error| {
                CommitFailure::Uncertain(Error::new(
                    "E_IO",
                    format!("read database size after compaction: {error}"),
                ))
            })?
            .len();
        if after_bytes == 0 {
            return Err(CommitFailure::Uncertain(Error::new(
                "E_STORAGE",
                "database disappeared during compaction; reopen and run an integrity check",
            )));
        }
        Ok(closed_identity.length)
    }

    fn read_compaction_token(&self) -> Result<Option<[u8; 32]>> {
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin compaction token read", error))?;
        let table = transaction
            .open_table(META)
            .map_err(|error| storage_error("open compaction token meta", error))?;
        let Some(value) = table
            .get(COMPACTION_TOKEN_KEY)
            .map_err(|error| storage_error("read compaction token", error))?
        else {
            return Ok(None);
        };
        let token: [u8; 32] = value.value().try_into().map_err(|_| {
            Error::new(
                "E_STORAGE",
                "stored compaction proof token has invalid length",
            )
        })?;
        Ok(Some(token))
    }

    fn rotate_compaction_token(&mut self) -> std::result::Result<(), CommitFailure> {
        let mut token = [0_u8; 32];
        getrandom::fill(&mut token).map_err(|error| {
            CommitFailure::Definite(Error::new(
                "E_STORAGE",
                format!("generate compaction proof token: {error}"),
            ))
        })?;
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin compaction token write", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("set compaction token durability", error))?;
        {
            let mut table = transaction
                .open_table(META)
                .map_err(|error| CommitFailure::definite("open compaction token meta", error))?;
            table
                .insert(COMPACTION_TOKEN_KEY, token.as_slice())
                .map_err(|error| CommitFailure::definite("write compaction token", error))?;
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit compaction token", error))?;
        self.compaction_token = Some(token);
        Ok(())
    }

    pub(crate) fn committed_view(
        &self,
        database: &Database,
    ) -> Result<(Arc<Database>, Arc<dyn TypedRowSource>)> {
        if self.committed.layout.format < LEGACY_BOUNDED_STORAGE_FORMAT_VERSION {
            let database = Arc::new(database.clone());
            let source: Arc<dyn TypedRowSource> = database.clone();
            return Ok((database, source));
        }
        let metadata = Arc::new(database.metadata_only()?);
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin committed redb read view", error))?;
        let (meta, layout, generation) = {
            let table = transaction
                .open_table(META)
                .map_err(|error| storage_error("open committed meta table", error))?;
            read_meta(&table)?
        };
        if layout != self.committed.layout
            || generation != self.committed.generation
            || meta != database.durable_meta()
        {
            return Err(Error::new(
                "E_STORAGE_REOPEN_REQUIRED",
                "committed redb read view does not match the published database state",
            ));
        }
        let source: Arc<dyn TypedRowSource> = Arc::new(RedbReadSource::new(
            transaction,
            metadata.clone(),
            generation.active,
            layout.index,
        ));
        Ok((metadata, source))
    }

    pub(crate) fn stored_header(&self) -> Result<Option<String>> {
        self.committed
            .layout
            .has_header()
            .then(|| StorageHeader::encode_transport(self.committed.layout))
            .transpose()
    }

    pub(crate) fn required_storage_capabilities(&self) -> Option<Vec<String>> {
        self.committed
            .layout
            .has_header()
            .then(|| self.committed.layout.required_capabilities())
    }

    pub(crate) fn configure_restore_layout(&mut self, encoded: &str) -> Result<()> {
        if self.committed.meta.sequence != 0
            || self.committed.meta.schema_revision != 0
            || self.committed.journal.is_some()
        {
            return Err(Error::new(
                "E_STORAGE",
                "restore layout requires a fresh empty database",
            ));
        }
        self.restore_layout = Some(StorageHeader::decode_transport(encoded)?);
        Ok(())
    }

    pub(crate) fn versions(&self) -> StorageVersions {
        let layout = self.committed.layout;
        StorageVersions {
            format: layout.format,
            catalog_codec: layout.catalog,
            value_codec: layout.value,
            index_key_codec: layout.index,
            migration_codec: layout.migration,
            receipt_codec: layout.receipt,
            maintenance_codec: layout.maintenance,
            journal_codec: layout.journal,
            backup_codec: layout.backup_format(),
        }
    }

    pub(crate) fn supports_maps(&self) -> bool {
        self.write_layout().supports_maps()
    }

    pub(crate) fn supports_generated_defaults(&self) -> bool {
        self.write_layout().supports_generated_defaults()
    }

    pub(crate) fn supports_references(&self) -> bool {
        self.write_layout().supports_references()
    }

    pub(crate) fn supports_partial_indexes(&self) -> bool {
        self.write_layout().supports_partial_indexes()
    }

    pub(crate) fn backup_journal_status(&self) -> crate::backup::incremental::BackupJournalStatus {
        self.committed.journal.as_ref().map_or_else(
            || crate::backup::incremental::BackupJournalStatus {
                version: crate::backup::incremental::BACKUP_JOURNAL_STATUS_VERSION,
                storage_format: self.committed.layout.format,
                state: crate::backup::incremental::BackupJournalState::Disabled,
                chain_id: None,
                baseline_sequence: None,
                exported_sequence: None,
                exported_checksum: None,
                head_sequence: self.committed.meta.sequence,
                first_retained_sequence: None,
                last_retained_sequence: None,
                commit_count: 0,
                expanded_bytes: 0,
                max_commits: 0,
                max_bytes: 0,
                head_checksum: None,
            },
            |state| state.status(self.committed.layout.format, self.committed.meta.sequence),
        )
    }

    pub(crate) fn incremental_baseline_source(&self, chain_id: &str) -> Result<BaselineSource> {
        if self.committed.journal.as_ref().is_some_and(|journal| {
            journal.commit_count != 0 || journal.exported_sequence != self.committed.meta.sequence
        }) {
            return Err(Error::new(
                "E_BACKUP_CHAIN",
                "checkpoint baseline requires the journal to be exported through the database head",
            ));
        }
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin incremental baseline read", error))?;
        let generation = self.committed.generation.active;
        let (lower, upper) = generation_scan_bounds(generation)?;
        let bounds = || (borrowed_bound(&lower), borrowed_bound(&upper));
        let catalog = match generation {
            GenerationRef::Legacy0 => transaction
                .open_table(CATALOG)
                .map_err(|error| storage_error("open baseline catalog", error))?,
            GenerationRef::Generated(_) => transaction
                .open_table(GENERATION_CATALOG)
                .map_err(|error| storage_error("open baseline catalog", error))?,
        };
        let rows = match generation {
            GenerationRef::Legacy0 => transaction
                .open_table(ROWS)
                .map_err(|error| storage_error("open baseline rows", error))?,
            GenerationRef::Generated(_) => transaction
                .open_table(GENERATION_ROWS)
                .map_err(|error| storage_error("open baseline rows", error))?,
        };
        let mut frames = vec![ArchiveFrame::new(
            1,
            serde_json::to_vec(&ArchiveMetaRecord {
                sequence: self.committed.meta.sequence,
                schema_revision: self.committed.meta.schema_revision,
                next_catalog_id: self.committed.meta.next_catalog_id,
                schema_hash: self.committed.meta.schema_hash.clone(),
            })
            .map_err(|error| Error::new("E_STORAGE", format!("encode baseline meta: {error}")))?,
        )];
        for entry in catalog
            .range::<&[u8]>(bounds())
            .map_err(|error| storage_error("scan baseline catalog", error))?
        {
            let (key, value) =
                entry.map_err(|error| storage_error("read baseline catalog", error))?;
            frames.push(ArchiveFrame::write(
                2,
                logical_generation_key(generation, key.value())?,
                value.value(),
            )?);
        }
        for entry in rows
            .range::<&[u8]>(bounds())
            .map_err(|error| storage_error("scan baseline rows", error))?
        {
            let (key, value) = entry.map_err(|error| storage_error("read baseline row", error))?;
            frames.push(ArchiveFrame::write(
                3,
                logical_generation_key(generation, key.value())?,
                value.value(),
            )?);
        }
        let migrations = transaction
            .open_table(MIGRATION_LEDGER)
            .map_err(|error| storage_error("open baseline migration ledger", error))?;
        for entry in migrations
            .iter()
            .map_err(|error| storage_error("scan baseline migration ledger", error))?
        {
            let (key, value) =
                entry.map_err(|error| storage_error("read baseline migration", error))?;
            frames.push(ArchiveFrame::write(
                4,
                &key.value().to_be_bytes(),
                value.value(),
            )?);
        }
        let receipts = transaction
            .open_table(IDEMPOTENCY_RECEIPTS)
            .map_err(|error| storage_error("open baseline receipts", error))?;
        for entry in receipts
            .iter()
            .map_err(|error| storage_error("scan baseline receipts", error))?
        {
            let (key, value) =
                entry.map_err(|error| storage_error("read baseline receipt", error))?;
            frames.push(ArchiveFrame::write(5, key.value(), value.value())?);
        }
        let mut identity = Sha256::new();
        identity.update(b"unionid-incremental-database-v1\0");
        identity.update(self.committed.meta.cursor_instance_id);
        Ok(BaselineSource {
            record_codec: if self.committed.layout.has_header() {
                2
            } else {
                1
            },
            previous_storage_format: self.committed.layout.format,
            header: ArchiveHeader {
                chain_id: chain_id.to_owned(),
                database_digest: format!("sha256:{:x}", identity.finalize()),
                first_sequence: self.committed.meta.sequence,
                last_sequence: self.committed.meta.sequence,
                catalog_codec: u32::from(self.committed.layout.catalog),
                value_codec: u32::from(self.committed.layout.value),
                receipt_codec: u32::from(self.committed.layout.receipt),
                required_capabilities: self.committed.layout.archive_required_capabilities(),
                storage_header: if self.committed.layout.has_header() {
                    Some(StorageHeader::encode_transport(
                        self.committed.layout.with_journal().ok_or_else(|| {
                            Error::new(
                                "E_BACKUP_CHAIN",
                                "storage layout cannot install journal codec",
                            )
                        })?,
                    )?)
                } else {
                    None
                },
            },
            frames,
        })
    }

    pub(crate) fn incremental_journal_source(
        &self,
        through_sequence: Option<u64>,
    ) -> Result<Option<JournalSource>> {
        let state = self
            .committed
            .journal
            .as_ref()
            .ok_or_else(|| Error::new("E_BACKUP_CHAIN", "backup journal is not active"))?;
        let Some(first) = state.first_retained_sequence else {
            return Ok(None);
        };
        let last = through_sequence.unwrap_or(state.last_retained_sequence.unwrap_or(first));
        if last < first || last > state.last_retained_sequence.unwrap_or(first) {
            return Err(Error::new(
                "E_BACKUP_CHAIN",
                "export sequence is outside the retained journal range",
            ));
        }
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin backup journal export read", error))?;
        let table = transaction
            .open_table(BACKUP_JOURNAL)
            .map_err(|error| storage_error("open backup journal for export", error))?;
        let mut frames = Vec::new();
        let mut commits = 0u64;
        let mut last_checksum = None;
        let mut layout_at_cutoff = None;
        for entry in table
            .iter()
            .map_err(|error| storage_error("scan backup journal for export", error))?
        {
            let (key, value) =
                entry.map_err(|error| storage_error("read backup journal for export", error))?;
            let (sequence, _) = decode_journal_key(key.value())?;
            let (kind, payload) = decode_journal_record(value.value())?;
            if sequence > last {
                if kind == 26 && layout_at_cutoff.is_none() {
                    layout_at_cutoff = Some(decode_header_transition(payload)?.0);
                }
                continue;
            }
            if kind == 25 {
                commits = commits.saturating_add(1);
                last_checksum = Some(
                    std::str::from_utf8(payload)
                        .map_err(|_| Error::new("E_STORAGE", "journal checksum is not UTF-8"))?
                        .to_owned(),
                );
            }
            frames.push(ArchiveFrame::new(kind, payload.to_vec()));
        }
        if commits == 0 || frames.last().is_none_or(|frame| frame.kind != 25) {
            return Err(Error::new(
                "E_BACKUP_CHAIN",
                "export range ends inside a journal commit",
            ));
        }
        let layout = layout_at_cutoff.unwrap_or(self.committed.layout);
        Ok(Some(JournalSource {
            record_codec: if layout.has_header() { 2 } else { 1 },
            header: ArchiveHeader {
                chain_id: state.chain_id.clone(),
                database_digest: String::new(),
                first_sequence: first,
                last_sequence: last,
                catalog_codec: u32::from(layout.catalog),
                value_codec: u32::from(layout.value),
                receipt_codec: u32::from(layout.receipt),
                required_capabilities: layout.archive_required_capabilities(),
                storage_header: layout
                    .has_header()
                    .then(|| StorageHeader::encode_transport(layout))
                    .transpose()?,
            },
            frames,
            last_commit_checksum: last_checksum.expect("complete journal commit has checksum"),
            commit_count: commits,
        }))
    }

    pub(crate) fn prune_exported_journal(
        &mut self,
        through_sequence: u64,
        commit_checksum: &str,
    ) -> std::result::Result<crate::backup::incremental::BackupJournalStatus, CommitFailure> {
        let expected = self.committed.journal.clone().ok_or_else(|| {
            CommitFailure::Definite(Error::new("E_BACKUP_CHAIN", "backup journal is not active"))
        })?;
        if through_sequence <= expected.exported_sequence {
            if through_sequence == expected.exported_sequence
                && commit_checksum == expected.exported_checksum
            {
                return Ok(self.backup_journal_status());
            }
            return Err(CommitFailure::Definite(Error::new(
                "E_BACKUP_CHAIN",
                "archive export head conflicts with the database export head",
            )));
        }
        let first = expected.first_retained_sequence.ok_or_else(|| {
            CommitFailure::Definite(Error::new(
                "E_BACKUP_CHAIN",
                "journal has no records to prune",
            ))
        })?;
        if first != expected.exported_sequence.saturating_add(1)
            || through_sequence > expected.last_retained_sequence.unwrap_or(first)
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_BACKUP_CHAIN",
                "archive export range is not a retained journal prefix",
            )));
        }
        let read = self
            .database
            .begin_read()
            .map_err(|error| CommitFailure::definite("begin exported journal prune read", error))?;
        let table = read
            .open_table(BACKUP_JOURNAL)
            .map_err(|error| CommitFailure::definite("open exported journal prune read", error))?;
        let mut keys = Vec::new();
        let mut removed_bytes = 0u64;
        let mut removed_commits = 0u64;
        let mut actual_checksum = None;
        for entry in table
            .iter()
            .map_err(|error| CommitFailure::definite("scan exported journal prefix", error))?
        {
            let (key, value) = entry
                .map_err(|error| CommitFailure::definite("read exported journal prefix", error))?;
            let (sequence, _) = decode_journal_key(key.value()).map_err(CommitFailure::Definite)?;
            if sequence > through_sequence {
                break;
            }
            let (kind, payload) =
                decode_journal_record(value.value()).map_err(CommitFailure::Definite)?;
            removed_bytes = removed_bytes
                .checked_add(usize_u64(key.value().len()))
                .and_then(|value_bytes| value_bytes.checked_add(usize_u64(value.value().len())))
                .ok_or_else(|| {
                    CommitFailure::Definite(Error::new(
                        "E_LIMIT",
                        "journal prune byte count overflow",
                    ))
                })?;
            if kind == 25 {
                removed_commits = removed_commits.saturating_add(1);
                actual_checksum = Some(
                    std::str::from_utf8(payload)
                        .map_err(|_| {
                            CommitFailure::Definite(Error::new(
                                "E_STORAGE",
                                "journal checksum is not UTF-8",
                            ))
                        })?
                        .to_owned(),
                );
            }
            keys.push(key.value().to_vec());
        }
        drop(table);
        drop(read);
        if actual_checksum.as_deref() != Some(commit_checksum) {
            return Err(CommitFailure::Definite(Error::new(
                "E_BACKUP_CHAIN",
                "archive export checksum does not match the retained journal prefix",
            )));
        }
        let mut next = expected.clone();
        next.exported_sequence = through_sequence;
        next.exported_checksum = commit_checksum.to_owned();
        next.commit_count = next
            .commit_count
            .checked_sub(removed_commits)
            .ok_or_else(|| {
                CommitFailure::Definite(Error::new(
                    "E_STORAGE",
                    "journal prune commit count underflow",
                ))
            })?;
        next.expanded_bytes = next
            .expanded_bytes
            .checked_sub(removed_bytes)
            .ok_or_else(|| {
                CommitFailure::Definite(Error::new(
                    "E_STORAGE",
                    "journal prune byte count underflow",
                ))
            })?;
        if next.commit_count == 0 {
            next.first_retained_sequence = None;
            next.last_retained_sequence = None;
        } else {
            next.first_retained_sequence = through_sequence.checked_add(1);
        }
        let encoded = encode_journal_state(&next).map_err(CommitFailure::Definite)?;
        self.invalidate_compaction_proof()
            .map_err(CommitFailure::Definite)?;
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin exported journal prune", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure exported journal prune", error))?;
        transaction.set_two_phase_commit(true);
        {
            let mut states = transaction
                .open_table(BACKUP_CHAIN_STATE)
                .map_err(|error| {
                    CommitFailure::definite("open backup chain state for prune", error)
                })?;
            let stored = states
                .get(JOURNAL_STATE_KEY)
                .map_err(|error| {
                    CommitFailure::definite("read backup chain state for prune", error)
                })?
                .ok_or_else(|| {
                    CommitFailure::Definite(Error::new(
                        "E_BACKUP_CHAIN",
                        "backup chain state disappeared",
                    ))
                })?;
            let actual = decode_journal_state(stored.value()).map_err(CommitFailure::Definite)?;
            drop(stored);
            if actual != expected {
                return Err(CommitFailure::Definite(Error::new(
                    "E_BACKUP_CHAIN",
                    "backup chain changed before journal prune",
                )));
            }
            states
                .insert(JOURNAL_STATE_KEY, encoded.as_slice())
                .map_err(|error| {
                    CommitFailure::definite("update backup chain state for prune", error)
                })?;
        }
        {
            let mut journal = transaction
                .open_table(BACKUP_JOURNAL)
                .map_err(|error| CommitFailure::definite("open backup journal for prune", error))?;
            for key in keys {
                journal.remove(key.as_slice()).map_err(|error| {
                    CommitFailure::definite("remove exported journal record", error)
                })?;
            }
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit exported journal prune", error))?;
        self.committed.journal = Some(next);
        Ok(self.backup_journal_status())
    }

    pub(crate) fn enable_backup_journal(
        &mut self,
        config: &crate::backup::incremental::BackupJournalConfig,
    ) -> std::result::Result<crate::backup::incremental::BackupJournalStatus, CommitFailure> {
        validate_journal_config(config, self.committed.meta.sequence)
            .map_err(CommitFailure::Definite)?;
        if let Some(current) = &self.committed.journal {
            if current.chain_id == config.chain_id
                && current.baseline_sequence == config.baseline_sequence
                && current.exported_checksum == config.baseline_checksum
                && current.max_commits == config.max_commits
                && current.max_bytes == config.max_bytes
            {
                return Ok(self.backup_journal_status());
            }
            return Err(CommitFailure::Definite(Error::new(
                "E_BACKUP_CHAIN",
                "another backup journal chain is already active",
            )));
        }
        if !self.committed.layout.supports_generation_envelope() {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE_REQUIRED",
                "backup journaling requires storage format 6",
            )));
        }
        if self
            .maintenance_info()
            .map_err(CommitFailure::Definite)?
            .is_some()
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_IN_PROGRESS",
                "backup journaling cannot be enabled during migration maintenance",
            )));
        }
        self.invalidate_compaction_proof()
            .map_err(CommitFailure::Definite)?;
        let previous_layout = self.committed.layout;
        let layout = previous_layout.with_journal().ok_or_else(|| {
            CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE_REQUIRED",
                "backup journaling requires storage format 6",
            ))
        })?;
        let state = JournalState {
            version: JOURNAL_CODEC_VERSION,
            chain_id: config.chain_id.clone(),
            baseline_sequence: config.baseline_sequence,
            exported_sequence: config.baseline_sequence,
            exported_checksum: config.baseline_checksum.clone(),
            head_checksum: config.baseline_checksum.clone(),
            first_retained_sequence: None,
            last_retained_sequence: None,
            commit_count: 0,
            expanded_bytes: 0,
            max_commits: config.max_commits,
            max_bytes: config.max_bytes,
        };
        let encoded = encode_journal_state(&state).map_err(CommitFailure::Definite)?;
        let expected = (
            self.committed.meta.clone(),
            previous_layout,
            self.committed.generation,
        );
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin backup journal enable", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure backup journal enable", error))?;
        transaction.set_two_phase_commit(true);
        {
            let mut meta = transaction
                .open_table(META)
                .map_err(|error| CommitFailure::definite("open backup journal meta", error))?;
            write_meta(
                &mut meta,
                Some(&expected),
                &self.committed.meta,
                layout,
                self.committed.generation,
            )
            .map_err(CommitFailure::Definite)?;
        }
        {
            let journal = transaction
                .open_table(BACKUP_JOURNAL)
                .map_err(|error| CommitFailure::definite("create backup journal table", error))?;
            if !journal
                .is_empty()
                .map_err(|error| CommitFailure::definite("inspect backup journal table", error))?
            {
                return Err(CommitFailure::Definite(Error::new(
                    "E_BACKUP_CHAIN",
                    "disabled backup journal contains unexpected records",
                )));
            }
        }
        {
            let mut states = transaction
                .open_table(BACKUP_CHAIN_STATE)
                .map_err(|error| CommitFailure::definite("create backup chain state", error))?;
            if !states
                .is_empty()
                .map_err(|error| CommitFailure::definite("inspect backup chain state", error))?
            {
                return Err(CommitFailure::Definite(Error::new(
                    "E_BACKUP_CHAIN",
                    "disabled backup chain contains unexpected state",
                )));
            }
            states
                .insert(JOURNAL_STATE_KEY, encoded.as_slice())
                .map_err(|error| CommitFailure::definite("enable backup chain state", error))?;
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit backup journal enable", error))?;
        self.committed.layout = layout;
        self.committed.journal = Some(state);
        Ok(self.backup_journal_status())
    }

    pub(crate) fn disable_backup_journal(
        &mut self,
        discard_unexported: bool,
    ) -> std::result::Result<crate::backup::incremental::BackupJournalStatus, CommitFailure> {
        let Some(expected) = self.committed.journal.clone() else {
            return Ok(self.backup_journal_status());
        };
        if expected.commit_count != 0 && !discard_unexported {
            return Err(CommitFailure::Definite(Error::new(
                "E_BACKUP_CHAIN",
                format!(
                    "backup journal retains sequences {}..{}; export them or explicitly discard unexported history",
                    expected
                        .first_retained_sequence
                        .unwrap_or(expected.exported_sequence),
                    expected
                        .last_retained_sequence
                        .unwrap_or(expected.exported_sequence)
                ),
            )));
        }
        self.invalidate_compaction_proof()
            .map_err(CommitFailure::Definite)?;
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin backup journal disable", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure backup journal disable", error))?;
        transaction.set_two_phase_commit(true);
        {
            let mut states = transaction
                .open_table(BACKUP_CHAIN_STATE)
                .map_err(|error| CommitFailure::definite("open backup chain state", error))?;
            let stored = states
                .get(JOURNAL_STATE_KEY)
                .map_err(|error| CommitFailure::definite("read backup chain state", error))?
                .ok_or_else(|| {
                    CommitFailure::Definite(Error::new(
                        "E_BACKUP_CHAIN",
                        "active backup chain state disappeared",
                    ))
                })?;
            let actual = decode_journal_state(stored.value()).map_err(CommitFailure::Definite)?;
            drop(stored);
            if actual != expected {
                return Err(CommitFailure::Definite(Error::new(
                    "E_BACKUP_CHAIN",
                    "backup chain state changed before disable",
                )));
            }
            states
                .remove(JOURNAL_STATE_KEY)
                .map_err(|error| CommitFailure::definite("disable backup chain state", error))?;
        }
        {
            let mut journal = transaction
                .open_table(BACKUP_JOURNAL)
                .map_err(|error| CommitFailure::definite("open backup journal table", error))?;
            let keys = journal
                .iter()
                .map_err(|error| CommitFailure::definite("iterate backup journal", error))?
                .map(|entry| {
                    entry
                        .map(|(key, _)| key.value().to_vec())
                        .map_err(|error| CommitFailure::definite("read backup journal key", error))
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for key in keys {
                journal.remove(key.as_slice()).map_err(|error| {
                    CommitFailure::definite("remove backup journal record", error)
                })?;
            }
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit backup journal disable", error))?;
        self.committed.journal = None;
        Ok(self.backup_journal_status())
    }

    pub(crate) fn maintenance_info(&self) -> Result<Option<MaintenanceInfo>> {
        if self.committed.layout.format < PRODUCTION_STORAGE_FORMAT_VERSION {
            return Ok(None);
        }
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin maintenance status transaction", error))?;
        read_maintenance_manifest(&transaction)
            .map(|entry| entry.map(|(_, manifest)| MaintenanceInfo::from_manifest(&manifest)))
    }

    fn read_manifest(&self, target_generation: u64) -> Result<MaintenanceManifest> {
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin maintenance manifest read", error))?;
        let table = transaction
            .open_table(MAINTENANCE_GENERATION)
            .map_err(|error| storage_error("open maintenance generation table", error))?;
        let value = table
            .get(target_generation)
            .map_err(|error| storage_error("read maintenance generation", error))?
            .ok_or_else(|| {
                Error::new("E_MAINTENANCE_REQUIRED", "maintenance manifest not found")
            })?;
        decode_maintenance_manifest(value.value())
    }

    fn generation_summary(
        &self,
        generation: GenerationRef,
        control: Option<&crate::control::ExecutionControl>,
    ) -> Result<GenerationSummary> {
        check_source_control(control)?;
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin generation summary", error))?;
        let catalog = match generation {
            GenerationRef::Legacy0 => transaction
                .open_table(CATALOG)
                .map_err(|error| storage_error("open generation catalog", error))?,
            GenerationRef::Generated(_) => transaction
                .open_table(GENERATION_CATALOG)
                .map_err(|error| storage_error("open generation catalog", error))?,
        };
        let rows = match generation {
            GenerationRef::Legacy0 => transaction
                .open_table(ROWS)
                .map_err(|error| storage_error("open generation rows", error))?,
            GenerationRef::Generated(_) => transaction
                .open_table(GENERATION_ROWS)
                .map_err(|error| storage_error("open generation rows", error))?,
        };
        let indexes = match generation {
            GenerationRef::Legacy0 => transaction
                .open_table(SECONDARY_INDEX)
                .map_err(|error| storage_error("open generation indexes", error))?,
            GenerationRef::Generated(_) => transaction
                .open_table(GENERATION_INDEX)
                .map_err(|error| storage_error("open generation indexes", error))?,
        };
        let (lower, upper) = generation_scan_bounds(generation)?;
        let mut catalog_values = BTreeMap::new();
        let mut logical_bytes = 0_u64;
        for entry in catalog
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("scan generation catalog", error))?
        {
            check_source_control(control)?;
            let (key, value) =
                entry.map_err(|error| storage_error("read generation catalog", error))?;
            let key = logical_generation_key(generation, key.value())?.to_vec();
            let value = value.value().to_vec();
            logical_bytes = logical_bytes
                .saturating_add(u64::try_from(key.len()).unwrap_or(u64::MAX))
                .saturating_add(u64::try_from(value.len()).unwrap_or(u64::MAX));
            catalog_values.insert(key, value);
        }
        let mut row_count = 0_u64;
        let mut rolling_digest = empty_rolling_digest();
        for entry in rows
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("scan generation rows", error))?
        {
            check_source_control(control)?;
            let (key, value) =
                entry.map_err(|error| storage_error("read generation row", error))?;
            let key = logical_generation_key(generation, key.value())?.to_vec();
            let value = value.value().to_vec();
            logical_bytes = logical_bytes
                .saturating_add(u64::try_from(key.len()).unwrap_or(u64::MAX))
                .saturating_add(u64::try_from(value.len()).unwrap_or(u64::MAX));
            rolling_digest = advance_rolling_digest_entry(&rolling_digest, &key, &value)?;
            row_count = row_count.saturating_add(1);
        }
        let mut index_count = 0_u64;
        for entry in indexes
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("scan generation indexes", error))?
        {
            check_source_control(control)?;
            let (key, _) = entry.map_err(|error| storage_error("read generation index", error))?;
            let key = logical_generation_key(generation, key.value())?;
            logical_bytes =
                logical_bytes.saturating_add(u64::try_from(key.len()).unwrap_or(u64::MAX));
            index_count = index_count.saturating_add(1);
        }
        Ok(GenerationSummary {
            catalog_digest: digest_bytes_map(&catalog_values),
            rows: row_count,
            indexes: index_count,
            logical_bytes,
            rolling_digest,
        })
    }

    pub(crate) fn start_maintenance(
        &mut self,
        source: &Database,
        target: &Database,
        file: &MigrationFile,
    ) -> std::result::Result<MaintenanceInfo, CommitFailure> {
        if !self.committed.layout.supports_generation_envelope() {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE_REQUIRED",
                "recoverable migrations require storage format 6 through 13",
            )));
        }
        if source.durable_meta() != self.committed.meta {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "migration source no longer matches the committed database",
            )));
        }
        if target.sequence != source.sequence.saturating_add(1)
            || target.schema_info().revision != source.schema_info().revision.saturating_add(1)
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "migration target does not extend the source identity",
            )));
        }
        let target_id = self.committed.generation.next_id;
        let target_generation = GenerationRef::Generated(target_id);
        let next_id = target_id.checked_add(1).ok_or_else(|| {
            CommitFailure::Definite(Error::new("E_LIMIT", "maintenance generation ID exhausted"))
        })?;
        let target_state = GenerationState {
            active: target_generation,
            next_id,
        };
        let prepared = PreparedState::new_in_generation(
            target,
            &ReceiptMap::new(),
            self.committed.layout,
            target_state,
        )
        .map_err(CommitFailure::Definite)?;
        if !prepared.rows.is_empty() || !prepared.secondary_indexes.is_empty() {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "maintenance target planning must not contain resident rows",
            )));
        }
        let catalog_bytes = map_bytes(&prepared.catalog);
        if catalog_bytes > MAINTENANCE_GENERATION_MAX_BYTES {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_LIMIT",
                "target generation catalog exceeds the 1 GiB logical budget",
            )));
        }
        let now = maintenance_time_ms().map_err(CommitFailure::Definite)?;
        let manifest = MaintenanceManifest {
            state: MaintenanceState::Building,
            source: self.committed.generation.active,
            target: target_generation,
            database_instance: source.durable_meta().cursor_instance_id,
            migration_id: file.id.clone(),
            migration_parent: file.parent.clone(),
            migration_checksum: file.checksum.clone(),
            source_schema_revision: source.schema_info().revision,
            source_schema_hash: source.schema_info().hash,
            source_sequence: source.sequence,
            target_schema_revision: target.schema_info().revision,
            target_schema_hash: target.schema_info().hash,
            target_catalog_digest: digest_bytes_map(&prepared.catalog),
            checkpoint: None,
            source_rows_seen: 0,
            target_rows_written: 0,
            index_entries_written: 0,
            logical_bytes: catalog_bytes,
            rolling_digest: empty_rolling_digest(),
            executor_version: MAINTENANCE_EXECUTOR_VERSION,
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
        };
        let expected = (
            self.committed.meta.clone(),
            self.committed.layout,
            self.committed.generation,
        );
        let next_generation = GenerationState {
            active: self.committed.generation.active,
            next_id,
        };
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin maintenance start", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure maintenance start", error))?;
        transaction.set_two_phase_commit(true);
        {
            let mut manifests = transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("open maintenance manifest", error))?;
            if manifests
                .iter()
                .map_err(|error| CommitFailure::definite("read maintenance manifest", error))?
                .next()
                .is_some()
            {
                return Err(CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_CONFLICT",
                    "another maintenance generation already exists",
                )));
            }
            let encoded =
                encode_maintenance_manifest(&manifest).map_err(CommitFailure::Definite)?;
            manifests
                .insert(target_id, encoded.as_slice())
                .map_err(|error| CommitFailure::definite("write maintenance manifest", error))?;
        }
        {
            let mut catalog = transaction
                .open_table(GENERATION_CATALOG)
                .map_err(|error| CommitFailure::definite("open generation catalog", error))?;
            for (key, value) in &prepared.catalog {
                let key = encode_generation_key(target_id, key).map_err(CommitFailure::Definite)?;
                if catalog
                    .insert(key.as_slice(), value.as_slice())
                    .map_err(|error| {
                        CommitFailure::definite("write target generation catalog", error)
                    })?
                    .is_some()
                {
                    return Err(CommitFailure::Definite(Error::new(
                        "E_STORAGE",
                        "new maintenance generation already contains catalog data",
                    )));
                }
            }
        }
        {
            let mut meta = transaction
                .open_table(META)
                .map_err(|error| CommitFailure::definite("open maintenance meta", error))?;
            write_meta(
                &mut meta,
                Some(&expected),
                &self.committed.meta,
                self.committed.layout,
                next_generation,
            )
            .map_err(CommitFailure::Definite)?;
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit maintenance start", error))?;
        self.committed.generation = next_generation;
        Ok(MaintenanceInfo::from_manifest(&manifest))
    }

    pub(crate) fn append_maintenance_batch(
        &mut self,
        file: &MigrationFile,
        target_batch: &Database,
        checkpoint: (u64, RowId),
        source_rows: usize,
    ) -> std::result::Result<MaintenanceInfo, CommitFailure> {
        if source_rows == 0 || source_rows > SOURCE_BATCH_MAX_ROWS {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_LIMIT",
                "maintenance source batch must contain 1 to 1024 rows",
            )));
        }
        let current = self
            .maintenance_info()
            .map_err(CommitFailure::Definite)?
            .ok_or_else(|| {
                CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_REQUIRED",
                    "no maintenance generation is available to build",
                ))
            })?;
        if current.state != MaintenanceState::Building {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "maintenance generation is not in the building state",
            )));
        }
        verify_maintenance_file(&current, file).map_err(CommitFailure::Definite)?;
        if current
            .checkpoint
            .is_some_and(|previous| checkpoint <= previous)
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "maintenance checkpoint must advance monotonically",
            )));
        }
        let target_id = current.target_generation;
        let target_state = GenerationState {
            active: GenerationRef::Generated(target_id),
            next_id: self.committed.generation.next_id,
        };
        let prepared = PreparedState::new_in_generation(
            target_batch,
            &ReceiptMap::new(),
            self.committed.layout,
            target_state,
        )
        .map_err(CommitFailure::Definite)?;
        if digest_bytes_map(&prepared.catalog)
            != self
                .read_manifest(target_id)
                .map_err(CommitFailure::Definite)?
                .target_catalog_digest
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "migration target catalog changed while building",
            )));
        }
        let batch_bytes =
            map_bytes(&prepared.rows).saturating_add(set_bytes(&prepared.secondary_indexes));
        if batch_bytes > u64::try_from(MAINTENANCE_TARGET_BATCH_MAX_BYTES).unwrap() {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_LIMIT",
                "maintenance target batch exceeds 32 MiB",
            )));
        }

        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin maintenance batch", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure maintenance batch", error))?;
        transaction.set_two_phase_commit(true);
        let mut manifest = {
            let manifests = transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("open maintenance manifest", error))?;
            let value = manifests
                .get(target_id)
                .map_err(|error| CommitFailure::definite("read maintenance manifest", error))?
                .ok_or_else(|| {
                    CommitFailure::Definite(Error::new(
                        "E_MAINTENANCE_CONFLICT",
                        "maintenance manifest disappeared",
                    ))
                })?;
            decode_maintenance_manifest(value.value()).map_err(CommitFailure::Definite)?
        };
        verify_manifest_file(&manifest, file).map_err(CommitFailure::Definite)?;
        if manifest.state != MaintenanceState::Building
            || manifest
                .checkpoint
                .is_some_and(|previous| checkpoint <= previous)
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "maintenance checkpoint or state changed before the batch",
            )));
        }
        let next_bytes = manifest
            .logical_bytes
            .checked_add(batch_bytes)
            .ok_or_else(|| {
                CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_LIMIT",
                    "maintenance logical byte counter overflow",
                ))
            })?;
        if next_bytes > MAINTENANCE_GENERATION_MAX_BYTES {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_LIMIT",
                "target generation exceeds the 1 GiB logical budget",
            )));
        }
        {
            let mut rows = transaction
                .open_table(GENERATION_ROWS)
                .map_err(|error| CommitFailure::definite("open target generation rows", error))?;
            for (key, value) in &prepared.rows {
                let key = encode_generation_key(target_id, key).map_err(CommitFailure::Definite)?;
                if rows
                    .insert(key.as_slice(), value.as_slice())
                    .map_err(|error| CommitFailure::definite("write target generation row", error))?
                    .is_some()
                {
                    return Err(CommitFailure::Definite(Error::new(
                        "E_STORAGE",
                        "target generation row was already written",
                    )));
                }
            }
        }
        {
            let mut indexes = transaction.open_table(GENERATION_INDEX).map_err(|error| {
                CommitFailure::definite("open target generation indexes", error)
            })?;
            for key in &prepared.secondary_indexes {
                let key = encode_generation_key(target_id, key).map_err(CommitFailure::Definite)?;
                if indexes
                    .insert(key.as_slice(), 0)
                    .map_err(|error| {
                        CommitFailure::definite("write target generation index", error)
                    })?
                    .is_some()
                {
                    return Err(CommitFailure::Definite(Error::new(
                        "E_STORAGE",
                        "target generation index key was already written",
                    )));
                }
            }
        }
        manifest.checkpoint = Some(checkpoint);
        manifest.source_rows_seen = manifest
            .source_rows_seen
            .saturating_add(u64::try_from(source_rows).unwrap_or(u64::MAX));
        manifest.target_rows_written = manifest
            .target_rows_written
            .saturating_add(u64::try_from(prepared.rows.len()).unwrap_or(u64::MAX));
        manifest.index_entries_written = manifest
            .index_entries_written
            .saturating_add(u64::try_from(prepared.secondary_indexes.len()).unwrap_or(u64::MAX));
        manifest.logical_bytes = next_bytes;
        manifest.rolling_digest = advance_rolling_digest(&manifest.rolling_digest, &prepared.rows)
            .map_err(CommitFailure::Definite)?;
        manifest.updated_at_unix_ms = maintenance_time_ms().map_err(CommitFailure::Definite)?;
        {
            let mut manifests = transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("open maintenance manifest", error))?;
            let encoded =
                encode_maintenance_manifest(&manifest).map_err(CommitFailure::Definite)?;
            manifests
                .insert(target_id, encoded.as_slice())
                .map_err(|error| CommitFailure::definite("checkpoint maintenance batch", error))?;
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit maintenance batch", error))?;
        Ok(MaintenanceInfo::from_manifest(&manifest))
    }

    /// Validate an unpublished generation before atomically marking it Ready.
    /// Cancellation retains the last Building checkpoint for a later retry.
    pub(crate) fn mark_maintenance_ready(
        &mut self,
        file: &MigrationFile,
        target: &Database,
        control: Option<&crate::control::ExecutionControl>,
    ) -> std::result::Result<MaintenanceInfo, CommitFailure> {
        check_source_control(control).map_err(CommitFailure::Definite)?;
        let current = self
            .maintenance_info()
            .map_err(CommitFailure::Definite)?
            .ok_or_else(|| {
                CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_REQUIRED",
                    "no maintenance generation is available to validate",
                ))
            })?;
        verify_maintenance_file(&current, file).map_err(CommitFailure::Definite)?;
        if current.state == MaintenanceState::Ready {
            return Ok(current);
        }
        if current.state != MaintenanceState::Building
            || current.target_schema_revision != target.schema_info().revision
            || current.target_schema_hash != target.schema_info().hash
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "maintenance target identity changed before validation",
            )));
        }
        let target_generation = GenerationRef::Generated(current.target_generation);
        self.validate_bounded_integrity_with_reference_error(
            target,
            target_generation,
            || {
                Error::new(
                    "E_CONSTRAINT",
                    "reference target is missing in the migration candidate",
                )
                .constraint(crate::error::ConstraintKind::ReferenceMissing)
            },
            control,
        )
        .map_err(CommitFailure::Definite)?;
        let summary = self
            .generation_summary(target_generation, control)
            .map_err(CommitFailure::Definite)?;
        let manifest = self
            .read_manifest(current.target_generation)
            .map_err(CommitFailure::Definite)?;
        if summary.catalog_digest != manifest.target_catalog_digest
            || summary.rows != manifest.target_rows_written
            || summary.indexes != manifest.index_entries_written
            || summary.logical_bytes != manifest.logical_bytes
            || summary.rolling_digest != manifest.rolling_digest
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE",
                "target generation counters or rolling digest do not match its manifest",
            )));
        }
        check_source_control(control).map_err(CommitFailure::Definite)?;
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin maintenance validation", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure maintenance validation", error))?;
        transaction.set_two_phase_commit(true);
        let mut ready = {
            let manifests = transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("open maintenance manifest", error))?;
            let value = manifests
                .get(current.target_generation)
                .map_err(|error| CommitFailure::definite("read maintenance manifest", error))?
                .ok_or_else(|| {
                    CommitFailure::Definite(Error::new(
                        "E_MAINTENANCE_CONFLICT",
                        "maintenance manifest disappeared before validation",
                    ))
                })?;
            decode_maintenance_manifest(value.value()).map_err(CommitFailure::Definite)?
        };
        verify_manifest_file(&ready, file).map_err(CommitFailure::Definite)?;
        if ready.state != MaintenanceState::Building
            || ready.checkpoint != manifest.checkpoint
            || ready.rolling_digest != manifest.rolling_digest
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "maintenance generation changed during validation",
            )));
        }
        ready.state = MaintenanceState::Ready;
        ready.updated_at_unix_ms = maintenance_time_ms().map_err(CommitFailure::Definite)?;
        {
            let mut manifests = transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("open maintenance manifest", error))?;
            let encoded = encode_maintenance_manifest(&ready).map_err(CommitFailure::Definite)?;
            manifests
                .insert(current.target_generation, encoded.as_slice())
                .map_err(|error| CommitFailure::definite("mark maintenance ready", error))?;
        }
        check_source_control(control).map_err(CommitFailure::Definite)?;
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit maintenance validation", error))?;
        Ok(MaintenanceInfo::from_manifest(&ready))
    }

    pub(crate) fn cutover_maintenance(
        &mut self,
        file: &MigrationFile,
        target: &Database,
        control: Option<&crate::control::ExecutionControl>,
    ) -> std::result::Result<MaintenanceInfo, CommitFailure> {
        check_source_control(control).map_err(CommitFailure::Definite)?;
        let current = self
            .maintenance_info()
            .map_err(CommitFailure::Definite)?
            .ok_or_else(|| {
                CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_REQUIRED",
                    "no maintenance generation is ready for cutover",
                ))
            })?;
        verify_maintenance_file(&current, file).map_err(CommitFailure::Definite)?;
        if current.state != MaintenanceState::Ready
            || current.source_generation != self.committed.generation.active.encoded()
            || current.source_schema_revision != self.committed.meta.schema_revision
            || current.source_schema_hash != self.committed.meta.schema_hash
            || current.source_sequence != self.committed.meta.sequence
            || current.target_schema_revision != target.schema_info().revision
            || current.target_schema_hash != target.schema_info().hash
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "ready maintenance generation no longer matches the cutover source or target",
            )));
        }
        let migration_position = target
            .durable_migrations()
            .len()
            .checked_sub(1)
            .ok_or_else(|| {
                CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_CONFLICT",
                    "cutover target has no migration ledger entry",
                ))
            })?;
        let entry = &target.durable_migrations()[migration_position];
        if entry.id != file.id || entry.checksum != file.checksum {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "cutover migration ledger entry does not match the maintenance file",
            )));
        }
        let target_generation = GenerationRef::Generated(current.target_generation);
        let next_generation = GenerationState {
            active: target_generation,
            next_id: self.committed.generation.next_id,
        };
        let expected = (
            self.committed.meta.clone(),
            self.committed.layout,
            self.committed.generation,
        );
        let expected_manifest = self
            .read_manifest(current.target_generation)
            .map_err(CommitFailure::Definite)?;
        let mut reclaimable = expected_manifest.clone();
        reclaimable.state = MaintenanceState::Reclaimable;
        reclaimable.updated_at_unix_ms = maintenance_time_ms().map_err(CommitFailure::Definite)?;
        if self.committed.journal.is_some() {
            // The old full-state loader validated the source before deriving
            // its journal delta. Preserve that corruption boundary using a
            // bounded catalog view and row/index iterators instead of maps.
            let (metadata, _, _, _, _) =
                self.load_bounded_view().map_err(CommitFailure::Definite)?;
            self.validate_bounded_integrity_with_reference_error(
                &metadata,
                self.committed.generation.active,
                || Error::new("E_STORAGE", "reference source row has no target"),
                control,
            )
            .map_err(CommitFailure::Definite)?;
        }
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin maintenance cutover", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure maintenance cutover", error))?;
        transaction.set_two_phase_commit(true);
        {
            let mut meta = transaction
                .open_table(META)
                .map_err(|error| CommitFailure::definite("open cutover meta", error))?;
            write_meta(
                &mut meta,
                Some(&expected),
                &target.durable_meta(),
                self.committed.layout,
                next_generation,
            )
            .map_err(CommitFailure::Definite)?;
        }
        {
            let mut ledger = transaction
                .open_table(MIGRATION_LEDGER)
                .map_err(|error| CommitFailure::definite("open migration ledger", error))?;
            if ledger
                .get(u64::try_from(migration_position).unwrap_or(u64::MAX))
                .map_err(|error| CommitFailure::definite("read migration ledger", error))?
                .is_some()
            {
                return Err(CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_CONFLICT",
                    "cutover migration ledger position is already occupied",
                )));
            }
            let encoded = encode_migration_entry(entry).map_err(CommitFailure::Definite)?;
            ledger
                .insert(
                    u64::try_from(migration_position).unwrap_or(u64::MAX),
                    encoded.as_slice(),
                )
                .map_err(|error| CommitFailure::definite("append migration ledger", error))?;
        }
        {
            let mut manifests = transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("open maintenance manifest", error))?;
            let value = manifests
                .get(current.target_generation)
                .map_err(|error| CommitFailure::definite("read maintenance manifest", error))?
                .ok_or_else(|| {
                    CommitFailure::Definite(Error::new(
                        "E_MAINTENANCE_CONFLICT",
                        "maintenance manifest disappeared before cutover",
                    ))
                })?;
            let stored =
                decode_maintenance_manifest(value.value()).map_err(CommitFailure::Definite)?;
            drop(value);
            if stored != expected_manifest {
                return Err(CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_CONFLICT",
                    "maintenance manifest changed before cutover",
                )));
            }
            let encoded =
                encode_maintenance_manifest(&reclaimable).map_err(CommitFailure::Definite)?;
            manifests
                .insert(current.target_generation, encoded.as_slice())
                .map_err(|error| CommitFailure::definite("mark source reclaimable", error))?;
        }
        let journal = self
            .committed
            .journal
            .as_ref()
            .map(|state| {
                maintenance_journal::append(
                    &self.database,
                    &transaction,
                    state,
                    (self.committed.generation.active, target_generation),
                    target,
                    migration_position,
                    control,
                )
            })
            .transpose()
            .map_err(CommitFailure::Definite)?;
        check_source_control(control).map_err(CommitFailure::Definite)?;
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit maintenance cutover", error))?;
        self.committed.meta = target.durable_meta();
        self.committed.generation = next_generation;
        self.committed.catalog_canonical = true;
        if let Some(state) = journal {
            self.committed.journal = Some(state);
        }
        Ok(MaintenanceInfo::from_manifest(&reclaimable))
    }

    pub(crate) fn begin_maintenance_abort(
        &mut self,
    ) -> std::result::Result<Option<MaintenanceInfo>, CommitFailure> {
        let Some(current) = self.maintenance_info().map_err(CommitFailure::Definite)? else {
            return Ok(None);
        };
        if current.state == MaintenanceState::Reclaimable {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "an applied migration cannot be aborted; reclaim its old generation instead",
            )));
        }
        if current.state == MaintenanceState::Aborting {
            return Ok(Some(current));
        }
        let mut manifest = self
            .read_manifest(current.target_generation)
            .map_err(CommitFailure::Definite)?;
        if !matches!(
            manifest.state,
            MaintenanceState::Building | MaintenanceState::Ready
        ) {
            return Err(CommitFailure::Definite(Error::new(
                "E_MAINTENANCE_CONFLICT",
                "maintenance generation cannot enter abort cleanup from its current state",
            )));
        }
        manifest.state = MaintenanceState::Aborting;
        manifest.updated_at_unix_ms = maintenance_time_ms().map_err(CommitFailure::Definite)?;
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin maintenance abort", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure maintenance abort", error))?;
        transaction.set_two_phase_commit(true);
        {
            let mut manifests = transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("open maintenance manifest", error))?;
            let encoded =
                encode_maintenance_manifest(&manifest).map_err(CommitFailure::Definite)?;
            manifests
                .insert(current.target_generation, encoded.as_slice())
                .map_err(|error| CommitFailure::definite("mark maintenance aborting", error))?;
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit maintenance abort", error))?;
        Ok(Some(MaintenanceInfo::from_manifest(&manifest)))
    }

    pub(crate) fn reclaim_maintenance_step(&mut self) -> std::result::Result<bool, CommitFailure> {
        let Some(current) = self.maintenance_info().map_err(CommitFailure::Definite)? else {
            return Ok(true);
        };
        let manifest = self
            .read_manifest(current.target_generation)
            .map_err(CommitFailure::Definite)?;
        let generation = match manifest.state {
            MaintenanceState::Aborting => manifest.target,
            MaintenanceState::Reclaimable => manifest.source,
            MaintenanceState::Building | MaintenanceState::Ready => {
                return Err(CommitFailure::Definite(Error::new(
                    "E_MAINTENANCE_REQUIRED",
                    "maintenance generation must be aborted or cut over before cleanup",
                )));
            }
        };
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin generation reclaim", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure generation reclaim", error))?;
        transaction.set_two_phase_commit(true);
        let mut remaining = MAINTENANCE_RECLAIM_MAX_ENTRIES;
        match generation {
            GenerationRef::Legacy0 => {
                {
                    let mut table = transaction
                        .open_table(CATALOG)
                        .map_err(|error| CommitFailure::definite("open reclaim catalog", error))?;
                    remaining = remaining.saturating_sub(
                        delete_bytes_entries(&mut table, generation, remaining)
                            .map_err(CommitFailure::Definite)?,
                    );
                }
                {
                    let mut table = transaction
                        .open_table(ROWS)
                        .map_err(|error| CommitFailure::definite("open reclaim rows", error))?;
                    remaining = remaining.saturating_sub(
                        delete_bytes_entries(&mut table, generation, remaining)
                            .map_err(CommitFailure::Definite)?,
                    );
                }
                {
                    let mut table = transaction
                        .open_table(SECONDARY_INDEX)
                        .map_err(|error| CommitFailure::definite("open reclaim indexes", error))?;
                    let _ = delete_set_entries(&mut table, generation, remaining)
                        .map_err(CommitFailure::Definite)?;
                }
            }
            GenerationRef::Generated(_) => {
                {
                    let mut table = transaction
                        .open_table(GENERATION_CATALOG)
                        .map_err(|error| CommitFailure::definite("open reclaim catalog", error))?;
                    remaining = remaining.saturating_sub(
                        delete_bytes_entries(&mut table, generation, remaining)
                            .map_err(CommitFailure::Definite)?,
                    );
                }
                {
                    let mut table = transaction
                        .open_table(GENERATION_ROWS)
                        .map_err(|error| CommitFailure::definite("open reclaim rows", error))?;
                    remaining = remaining.saturating_sub(
                        delete_bytes_entries(&mut table, generation, remaining)
                            .map_err(CommitFailure::Definite)?,
                    );
                }
                {
                    let mut table = transaction
                        .open_table(GENERATION_INDEX)
                        .map_err(|error| CommitFailure::definite("open reclaim indexes", error))?;
                    let _ = delete_set_entries(&mut table, generation, remaining)
                        .map_err(CommitFailure::Definite)?;
                }
            }
        }
        let complete =
            generation_tables_empty(&transaction, generation).map_err(CommitFailure::Definite)?;
        {
            let mut manifests = transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("open maintenance manifest", error))?;
            if complete {
                manifests
                    .remove(current.target_generation)
                    .map_err(|error| {
                        CommitFailure::definite("remove maintenance manifest", error)
                    })?;
            } else {
                let mut updated = manifest;
                updated.updated_at_unix_ms =
                    maintenance_time_ms().map_err(CommitFailure::Definite)?;
                let encoded =
                    encode_maintenance_manifest(&updated).map_err(CommitFailure::Definite)?;
                manifests
                    .insert(current.target_generation, encoded.as_slice())
                    .map_err(|error| {
                        CommitFailure::definite("checkpoint generation reclaim", error)
                    })?;
            }
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit generation reclaim", error))?;
        Ok(complete)
    }

    pub(crate) fn upgrade(
        &mut self,
        database: &Database,
        receipts: &ReceiptMap,
        target: u32,
    ) -> std::result::Result<UpgradeResult, CommitFailure> {
        if !matches!(
            target,
            SCALAR_STORAGE_FORMAT_VERSION
                | LEGACY_BOUNDED_STORAGE_FORMAT_VERSION
                | PRODUCTION_STORAGE_FORMAT_VERSION
                | MAP_STORAGE_FORMAT_VERSION
                | MAP_JOURNAL_STORAGE_FORMAT_VERSION
                | PARTIAL_STORAGE_FORMAT_VERSION
                | PARTIAL_JOURNAL_STORAGE_FORMAT_VERSION
                | REFERENCE_STORAGE_FORMAT_VERSION
                | REFERENCE_JOURNAL_STORAGE_FORMAT_VERSION
                | CAPABILITY_STORAGE_FORMAT_VERSION
        ) {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE",
                format!("unsupported storage upgrade target {target}"),
            )));
        }
        let previous = self.committed.layout;
        if previous.format == target {
            return Ok(UpgradeResult {
                previous_format: previous.format,
                format: previous.format,
                changed: false,
            });
        }
        if previous.format > target {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE",
                "storage downgrades are not supported",
            )));
        }
        if target == MAP_STORAGE_FORMAT_VERSION
            && previous.format != PRODUCTION_STORAGE_FORMAT_VERSION
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE",
                "storage format 8 requires format 6",
            )));
        }
        if target == MAP_JOURNAL_STORAGE_FORMAT_VERSION
            && previous.format != JOURNAL_STORAGE_FORMAT_VERSION
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE",
                "storage format 9 requires format 7",
            )));
        }
        if target == PARTIAL_STORAGE_FORMAT_VERSION && previous.format != MAP_STORAGE_FORMAT_VERSION
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE",
                "storage format 10 requires format 8",
            )));
        }
        if target == PARTIAL_JOURNAL_STORAGE_FORMAT_VERSION
            && previous.format != MAP_JOURNAL_STORAGE_FORMAT_VERSION
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE",
                "storage format 11 requires format 9",
            )));
        }
        if (target == REFERENCE_STORAGE_FORMAT_VERSION
            && previous.format != PARTIAL_STORAGE_FORMAT_VERSION)
            || (target == REFERENCE_JOURNAL_STORAGE_FORMAT_VERSION
                && previous.format != PARTIAL_JOURNAL_STORAGE_FORMAT_VERSION)
        {
            return Err(CommitFailure::Definite(Error::new(
                "E_STORAGE_UPGRADE",
                "storage format 12/13 requires format 10/11 respectively",
            )));
        }
        if target == PRODUCTION_STORAGE_FORMAT_VERSION {
            if previous.format != LEGACY_BOUNDED_STORAGE_FORMAT_VERSION {
                return Err(CommitFailure::Definite(Error::new(
                    "E_STORAGE_UPGRADE",
                    "storage format 6 requires format 5; upgrade to 5 first",
                )));
            }
            let generation = GenerationState::legacy();
            let layout = StorageLayout::production();
            let expected = (database.durable_meta(), previous, self.committed.generation);
            let mut transaction = self
                .database
                .begin_write()
                .map_err(|error| CommitFailure::definite("begin format-6 upgrade", error))?;
            transaction
                .set_durability(Durability::Immediate)
                .map_err(|error| CommitFailure::definite("configure format-6 upgrade", error))?;
            transaction.set_two_phase_commit(true);
            transaction
                .open_table(GENERATION_CATALOG)
                .map_err(|error| CommitFailure::definite("create generation catalog", error))?;
            transaction
                .open_table(GENERATION_ROWS)
                .map_err(|error| CommitFailure::definite("create generation rows", error))?;
            transaction
                .open_table(GENERATION_INDEX)
                .map_err(|error| CommitFailure::definite("create generation index", error))?;
            transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| CommitFailure::definite("create maintenance generation", error))?;
            {
                let mut meta = transaction
                    .open_table(META)
                    .map_err(|error| CommitFailure::definite("open format-6 meta", error))?;
                write_meta(
                    &mut meta,
                    Some(&expected),
                    &database.durable_meta(),
                    layout,
                    generation,
                )
                .map_err(CommitFailure::Definite)?;
            }
            transaction
                .commit()
                .map_err(|error| CommitFailure::uncertain("commit format-6 upgrade", error))?;
            self.committed.layout = layout;
            self.committed.generation = generation;
            return Ok(UpgradeResult {
                previous_format: previous.format,
                format: target,
                changed: true,
            });
        }
        self.committed.layout = if target == CAPABILITY_STORAGE_FORMAT_VERSION {
            if self.committed.journal.as_ref().is_some_and(|state| {
                state.commit_count != 0 || state.exported_sequence != self.committed.meta.sequence
            }) {
                return Err(CommitFailure::Definite(Error::new(
                    "E_BACKUP_CHAIN",
                    "capability upgrade requires export through the committed head",
                )));
            }
            previous
                .to_header_layout()
                .map_err(CommitFailure::Definite)?
        } else {
            StorageLayout::for_format(target).ok_or_else(|| {
                CommitFailure::Definite(Error::new(
                    "E_STORAGE_UPGRADE",
                    format!("unsupported storage upgrade target {target}"),
                ))
            })?
        };
        if let Err(error) = self.commit(database, database, receipts) {
            self.committed.layout = previous;
            return Err(error);
        }
        Ok(UpgradeResult {
            previous_format: previous.format,
            format: target,
            changed: true,
        })
    }

    pub(crate) fn install_capabilities(
        &mut self,
        database: &Database,
        receipts: &ReceiptMap,
        capabilities: &[String],
    ) -> std::result::Result<UpgradeResult, CommitFailure> {
        let previous = self.committed.layout;
        let next = previous
            .install_capabilities(capabilities)
            .map_err(CommitFailure::Definite)?;
        if next == previous {
            return Ok(UpgradeResult {
                previous_format: previous.format,
                format: previous.format,
                changed: false,
            });
        }
        if self.committed.journal.as_ref().is_some_and(|state| {
            state.commit_count != 0 || state.exported_sequence != self.committed.meta.sequence
        }) {
            return Err(CommitFailure::Definite(Error::new(
                "E_BACKUP_CHAIN",
                "capability installation requires export through the committed head",
            )));
        }
        self.committed.layout = next;
        if let Err(error) = self.commit(database, database, receipts) {
            self.committed.layout = previous;
            return Err(error);
        }
        Ok(UpgradeResult {
            previous_format: previous.format,
            format: next.format,
            changed: true,
        })
    }

    pub(crate) fn commit(
        &mut self,
        _previous: &Database,
        database: &Database,
        receipts: &ReceiptMap,
    ) -> std::result::Result<DurableCommitProfile, CommitFailure> {
        let total_started = Instant::now();
        let prepare_started = Instant::now();
        validate_receipts(receipts, database.sequence).map_err(CommitFailure::Definite)?;
        let layout = self.restore_layout.unwrap_or(self.committed.layout);
        let reload_started = Instant::now();
        let (_, _, previous, _) = self.load().map_err(CommitFailure::Definite)?;
        let reload_previous_micros = elapsed_micros(reload_started);
        let encode_started = Instant::now();
        let mut next =
            PreparedState::new_in_generation(database, receipts, layout, self.committed.generation)
                .map_err(CommitFailure::Definite)?;
        let encode_next_micros = elapsed_micros(encode_started);
        let diff_started = Instant::now();
        let prepared = PreparedDelta::between(&previous, &next);
        let diff_micros = elapsed_micros(diff_started);
        let counts = prepared.counts();
        let prepare_micros = elapsed_micros(prepare_started);
        let transaction = self.commit_prepared(&prepared)?;
        next.journal = transaction.journal.clone();
        self.committed = DurableHead::from_prepared(&next);
        self.restore_layout = None;
        Ok(DurableCommitProfile {
            mode: DurableCommitMode::FullRebuild,
            total_micros: elapsed_micros(total_started),
            prepare_micros,
            reload_previous_micros,
            encode_next_micros,
            diff_micros,
            transaction_apply_micros: transaction.apply_micros,
            sync_micros: transaction.sync_micros,
            journal_micros: transaction.journal_micros,
            journal_bytes: transaction.journal_bytes,
            catalog_changes: counts.catalog_changes,
            row_changes: counts.row_changes,
            index_changes: counts.index_changes,
            migration_changes: counts.migration_changes,
            receipt_changes: counts.receipt_changes,
            encoded_change_bytes: counts.encoded_change_bytes,
        })
    }

    pub(crate) fn commit_incremental(
        &mut self,
        previous: &Database,
        previous_receipts: &ReceiptMap,
        database: &Database,
        receipts: &ReceiptMap,
        write_set: &LogicalWriteSet,
    ) -> std::result::Result<DurableCommitProfile, CommitFailure> {
        if !self.committed.catalog_canonical {
            // Opening a legacy catalog can schedule an in-place codec
            // normalization for the next successful write. That maintenance
            // rewrite intentionally uses the full-state path once.
            return self.commit(previous, database, receipts);
        }
        let total_started = Instant::now();
        let prepare_started = Instant::now();
        validate_receipts(receipts, database.sequence).map_err(CommitFailure::Definite)?;
        let prepared = PreparedDelta::incremental(
            previous,
            previous_receipts,
            database,
            &self.committed,
            receipts,
            write_set,
        )
        .map_err(CommitFailure::Definite)?;
        let counts = prepared.counts();
        let prepare_micros = elapsed_micros(prepare_started);
        let transaction = self.commit_prepared(&prepared)?;
        self.committed.layout = prepared.layout;
        self.committed.meta = prepared.meta.clone();
        self.committed.catalog_canonical = true;
        self.committed.journal = transaction.journal.clone();
        Ok(DurableCommitProfile {
            mode: DurableCommitMode::Incremental,
            total_micros: elapsed_micros(total_started),
            prepare_micros,
            transaction_apply_micros: transaction.apply_micros,
            sync_micros: transaction.sync_micros,
            journal_micros: transaction.journal_micros,
            journal_bytes: transaction.journal_bytes,
            catalog_changes: counts.catalog_changes,
            row_changes: counts.row_changes,
            index_changes: counts.index_changes,
            migration_changes: counts.migration_changes,
            receipt_changes: counts.receipt_changes,
            encoded_change_bytes: counts.encoded_change_bytes,
            ..DurableCommitProfile::default()
        })
    }

    fn commit_prepared(
        &mut self,
        prepared: &PreparedDelta,
    ) -> std::result::Result<TransactionProfile, CommitFailure> {
        let journal_prepare_started = Instant::now();
        let journal = self
            .committed
            .journal
            .as_ref()
            .map(|state| prepared.prepare_journal_append(state))
            .transpose()
            .map_err(CommitFailure::Definite)?;
        let mut journal_micros = if journal.is_some() {
            elapsed_micros(journal_prepare_started)
        } else {
            0
        };
        let apply_started = Instant::now();
        let mut transaction = self
            .database
            .begin_write()
            .map_err(|error| CommitFailure::definite("begin redb write transaction", error))?;
        transaction
            .set_durability(Durability::Immediate)
            .map_err(|error| CommitFailure::definite("configure redb durability", error))?;
        transaction.set_two_phase_commit(true);
        {
            let mut table = transaction
                .open_table(META)
                .map_err(|error| CommitFailure::definite("open meta table", error))?;
            write_meta(
                &mut table,
                prepared.expected_meta.as_ref(),
                &prepared.meta,
                prepared.layout,
                prepared.generation,
            )
            .map_err(CommitFailure::Definite)?;
        }
        match prepared.generation.active {
            GenerationRef::Legacy0 => {
                let mut catalog = transaction
                    .open_table(CATALOG)
                    .map_err(|error| CommitFailure::definite("open catalog table", error))?;
                apply_bytes_delta(&mut catalog, &prepared.catalog, "catalog entry")
                    .map_err(CommitFailure::Definite)?;
                let mut rows = transaction
                    .open_table(ROWS)
                    .map_err(|error| CommitFailure::definite("open rows table", error))?;
                apply_bytes_delta(&mut rows, &prepared.rows, "row")
                    .map_err(CommitFailure::Definite)?;
                let mut indexes = transaction.open_table(SECONDARY_INDEX).map_err(|error| {
                    CommitFailure::definite("open secondary index table", error)
                })?;
                apply_set_delta(&mut indexes, &prepared.secondary_indexes)
                    .map_err(CommitFailure::Definite)?;
            }
            GenerationRef::Generated(generation) => {
                let catalog_delta = generation_bytes_delta(&prepared.catalog, generation)
                    .map_err(CommitFailure::Definite)?;
                let row_delta = generation_bytes_delta(&prepared.rows, generation)
                    .map_err(CommitFailure::Definite)?;
                let index_delta = generation_set_delta(&prepared.secondary_indexes, generation)
                    .map_err(CommitFailure::Definite)?;
                let mut catalog = transaction
                    .open_table(GENERATION_CATALOG)
                    .map_err(|error| {
                        CommitFailure::definite("open generation catalog table", error)
                    })?;
                apply_bytes_delta(&mut catalog, &catalog_delta, "generation catalog entry")
                    .map_err(CommitFailure::Definite)?;
                let mut rows = transaction.open_table(GENERATION_ROWS).map_err(|error| {
                    CommitFailure::definite("open generation rows table", error)
                })?;
                apply_bytes_delta(&mut rows, &row_delta, "generation row")
                    .map_err(CommitFailure::Definite)?;
                let mut indexes = transaction.open_table(GENERATION_INDEX).map_err(|error| {
                    CommitFailure::definite("open generation index table", error)
                })?;
                apply_set_delta(&mut indexes, &index_delta).map_err(CommitFailure::Definite)?;
            }
        }
        if prepared.layout.supports_generation_envelope() {
            transaction
                .open_table(MAINTENANCE_GENERATION)
                .map_err(|error| {
                    CommitFailure::definite("open maintenance generation table", error)
                })?;
        }
        {
            let mut table = transaction
                .open_table(MIGRATION_LEDGER)
                .map_err(|error| CommitFailure::definite("open migration ledger table", error))?;
            apply_ledger_delta(&mut table, &prepared.migrations)
                .map_err(CommitFailure::Definite)?;
        }
        {
            let mut table = transaction
                .open_table(IDEMPOTENCY_RECEIPTS)
                .map_err(|error| {
                    CommitFailure::definite("open idempotency receipt table", error)
                })?;
            apply_bytes_delta(&mut table, &prepared.receipts, "idempotency receipt")
                .map_err(CommitFailure::Definite)?;
        }
        if prepared.layout.supports_journal() {
            let journal_apply_started = Instant::now();
            transaction
                .open_table(BACKUP_JOURNAL)
                .map_err(|error| CommitFailure::definite("open backup journal table", error))?;
            transaction
                .open_table(BACKUP_CHAIN_STATE)
                .map_err(|error| CommitFailure::definite("open backup chain state table", error))?;
            if let Some(append) = &journal {
                apply_journal_append(
                    &transaction,
                    self.committed
                        .journal
                        .as_ref()
                        .expect("journal append requires an active state"),
                    append,
                )
                .map_err(CommitFailure::Definite)?;
            }
            if journal.is_some() {
                journal_micros =
                    journal_micros.saturating_add(elapsed_micros(journal_apply_started));
            }
        }
        let apply_micros = elapsed_micros(apply_started);
        let sync_started = Instant::now();
        #[cfg(test)]
        if self.header_commit_exit == Some(false) {
            std::process::exit(73);
        }
        transaction
            .commit()
            .map_err(|error| CommitFailure::uncertain("commit redb transaction", error))?;
        #[cfg(test)]
        if self.header_commit_exit == Some(true) {
            std::process::exit(74);
        }
        Ok(TransactionProfile {
            apply_micros,
            sync_micros: elapsed_micros(sync_started),
            journal: journal
                .as_ref()
                .map(|append| append.state.clone())
                .or_else(|| self.committed.journal.clone()),
            journal_micros,
            journal_bytes: journal.as_ref().map_or(0, |append| append.encoded_bytes),
        })
    }

    pub(crate) fn check_integrity(
        &mut self,
    ) -> Result<(bool, Database, ReceiptMap, StorageCheckProfile)> {
        let total_started = Instant::now();
        let backend_started = Instant::now();
        let backend_clean = self.database.check_integrity().map_err(|error| {
            if matches!(error, redb::DatabaseError::TransactionInProgress) {
                Error::new(
                    "E_BUSY",
                    "redb integrity maintenance requires all read snapshots to be released",
                )
            } else {
                storage_error("check redb integrity", error)
            }
        })?;
        let backend_micros = elapsed_micros(backend_started);
        if self.committed.layout.supports_bounded_reads() {
            let logical_started = Instant::now();
            let (database, receipts, committed, source, _) = self.load_bounded_view()?;
            drop(source);
            let mut profile =
                self.validate_bounded_integrity_for(&database, committed.generation.active)?;
            profile.backend_micros = backend_micros;
            profile.logical_micros = elapsed_micros(logical_started);
            profile.total_micros = elapsed_micros(total_started);
            self.committed = committed;
            return Ok((backend_clean, database.as_ref().clone(), receipts, profile));
        }
        let logical_started = Instant::now();
        let (database, receipts, committed, open_profile) = self.load()?;
        self.committed = DurableHead::from_prepared(&committed);
        Ok((
            backend_clean,
            database,
            receipts,
            StorageCheckProfile {
                total_micros: elapsed_micros(total_started),
                backend_micros,
                logical_micros: elapsed_micros(logical_started),
                rows_checked: open_profile.row_entries,
                row_bytes: open_profile.row_bytes,
                index_entries_checked: open_profile.index_entries,
                index_key_bytes: open_profile.index_key_bytes,
                point_lookups: 0,
                working_peak_bytes: usize::try_from(
                    open_profile
                        .row_bytes
                        .saturating_add(open_profile.index_key_bytes),
                )
                .unwrap_or(usize::MAX),
                bounded: false,
            },
        ))
    }

    fn validate_bounded_integrity_for(
        &self,
        metadata: &Database,
        generation: GenerationRef,
    ) -> Result<StorageCheckProfile> {
        self.validate_bounded_integrity_with_reference_error(
            metadata,
            generation,
            || Error::new("E_STORAGE", "reference target is missing"),
            None,
        )
    }

    fn validate_bounded_integrity_with_reference_error(
        &self,
        metadata: &Database,
        generation: GenerationRef,
        missing_target_error: fn() -> Error,
        control: Option<&crate::control::ExecutionControl>,
    ) -> Result<StorageCheckProfile> {
        check_source_control(control)?;
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin integrity read transaction", error))?;
        let rows = match generation {
            GenerationRef::Legacy0 => transaction
                .open_table(ROWS)
                .map_err(|error| storage_error("open rows table", error))?,
            GenerationRef::Generated(_) => transaction
                .open_table(GENERATION_ROWS)
                .map_err(|error| storage_error("open generation rows table", error))?,
        };
        let indexes = match generation {
            GenerationRef::Legacy0 => transaction
                .open_table(SECONDARY_INDEX)
                .map_err(|error| storage_error("open secondary index table", error))?,
            GenerationRef::Generated(_) => transaction
                .open_table(GENERATION_INDEX)
                .map_err(|error| storage_error("open generation index table", error))?,
        };

        let mut tables = BTreeMap::<u64, DurableTable>::new();
        let mut definitions = BTreeMap::new();
        let mut by_table = BTreeMap::<u64, Vec<PostingDefinition<'_>>>::new();
        let catalog_entries = metadata.durable_catalog_entries();
        for entry in &catalog_entries {
            check_source_control(control)?;
            if let DurableCatalogEntry::Table(table) = entry {
                tables.insert(table.id, table.clone());
            }
        }
        for entry in &catalog_entries {
            check_source_control(control)?;
            let definition = match entry {
                DurableCatalogEntry::Reference(reference) => {
                    PostingDefinition::Reference(reference)
                }
                DurableCatalogEntry::Index { table, definition } => {
                    tables
                        .get(&definition.table_id)
                        .filter(|candidate| candidate.name == *table)
                        .ok_or_else(|| {
                            Error::new("E_STORAGE", "index references an unknown durable table")
                        })?;
                    PostingDefinition::Index(definition)
                }
                _ => continue,
            };
            if !tables.contains_key(&definition.table_id()) {
                return Err(Error::new("E_STORAGE", "posting source table is missing"));
            }
            by_table
                .entry(definition.table_id())
                .or_default()
                .push(definition);
            definitions.insert(definition.id(), definition);
        }

        let mut profile = StorageCheckProfile {
            bounded: true,
            ..StorageCheckProfile::default()
        };
        let mut expected_index_entries = 0_usize;
        let (row_lower, row_upper) = generation_scan_bounds(generation)?;
        for entry in rows
            .range::<&[u8]>((borrowed_bound(&row_lower), borrowed_bound(&row_upper)))
            .map_err(|error| storage_error("iterate rows for integrity check", error))?
        {
            check_source_control(control)?;
            let (key, value) =
                entry.map_err(|error| storage_error("read row for integrity check", error))?;
            let logical_key = logical_generation_key(generation, key.value())?;
            let (table_id, row_id) = decode_row_key(logical_key)?;
            let table = tables.get(&table_id).ok_or_else(|| {
                Error::new(
                    "E_STORAGE",
                    format!("row references unknown table ID {table_id}"),
                )
            })?;
            let row = metadata.decode_source_row(&table.name, row_id, value.value())?;
            profile.rows_checked = profile.rows_checked.saturating_add(1);
            profile.row_bytes = profile
                .row_bytes
                .saturating_add(u64::try_from(value.value().len()).unwrap_or(u64::MAX));
            let mut row_working = value.value().len();
            if let Some(table_postings) = by_table.get(&table_id) {
                for &definition in table_postings {
                    check_source_control(control)?;
                    let Some(indexed) = definition.project(metadata, table, &row)? else {
                        continue;
                    };
                    let expected = encode_index_key(
                        metadata,
                        definition.id(),
                        &indexed,
                        row_id,
                        self.committed.layout.index,
                    )?;
                    let physical_expected = physical_generation_key(generation, &expected)?;
                    row_working = row_working.saturating_add(physical_expected.len());
                    profile.point_lookups = profile.point_lookups.saturating_add(1);
                    if indexes
                        .get(physical_expected.as_slice())
                        .map_err(|error| storage_error("lookup expected index posting", error))?
                        .is_none()
                    {
                        return Err(Error::new(
                            "E_STORAGE",
                            format!(
                                "durable secondary indexes do not match the stored rows and catalog: row {row_id} is missing from {}",
                                definition.description(table)
                            ),
                        ));
                    }
                    expected_index_entries =
                        expected_index_entries.checked_add(1).ok_or_else(|| {
                            Error::new("E_STORAGE", "index posting cardinality overflow")
                        })?;
                    // Projection and posting consistency are common. Only a
                    // reference additionally requires a live target key.
                    if let PostingDefinition::Reference(reference) = definition {
                        let (_, target_index) = metadata.reference_target_index(reference)?;
                        let boundary = metadata
                            .reference_target_boundary(reference, &row.fields)?
                            .ok_or_else(|| {
                                Error::new("E_STORAGE", "present reference has no target boundary")
                            })?;
                        let bounds = (Bound::Included(boundary.clone()), Bound::Included(boundary));
                        let (lower, upper) = durable_index_bounds(
                            target_index.id,
                            reference.components.len() as u8,
                            &bounds,
                            self.committed.layout.index,
                        )?;
                        let lower = physical_generation_bound(generation, lower)?;
                        let upper = physical_generation_bound(generation, upper)?;
                        profile.point_lookups = profile.point_lookups.saturating_add(1);
                        let hit = indexes
                            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
                            .map_err(|error| storage_error("lookup reference target", error))?
                            .next()
                            .transpose()
                            .map_err(|error| storage_error("read reference target", error))?;
                        if hit.is_none() {
                            return Err(missing_target_error());
                        }
                    }
                }
            }
            profile.working_peak_bytes = profile.working_peak_bytes.max(row_working);
        }

        let mut previous_unique_prefix: Option<Vec<u8>> = None;
        let (index_lower, index_upper) = generation_scan_bounds(generation)?;
        for entry in indexes
            .range::<&[u8]>((borrowed_bound(&index_lower), borrowed_bound(&index_upper)))
            .map_err(|error| storage_error("iterate indexes for integrity check", error))?
        {
            check_source_control(control)?;
            let (key, _) =
                entry.map_err(|error| storage_error("read index for integrity check", error))?;
            let physical_key = key.value();
            let key = logical_generation_key(generation, physical_key)?;
            validate_index_key(key, self.committed.layout.index)?;
            let index_id = u64::from_be_bytes(key[6..14].try_into().unwrap());
            let component_count = key[14] as usize;
            let row_id = u64::from_be_bytes(key[key.len() - 8..].try_into().unwrap());
            let definition = *definitions.get(&index_id).ok_or_else(|| {
                Error::new(
                    "E_STORAGE",
                    format!("secondary index references unknown index ID {index_id}"),
                )
            })?;
            if component_count != definition.component_count() {
                return Err(Error::new(
                    "E_STORAGE",
                    "index posting component count does not match its catalog definition",
                ));
            }
            let table = tables
                .get(&definition.table_id())
                .ok_or_else(|| Error::new("E_STORAGE", "posting source table is missing"))?;
            let physical_row_key =
                physical_generation_key(generation, &encode_row_key(table.id, row_id))?;
            profile.point_lookups = profile.point_lookups.saturating_add(1);
            let stored_row = rows
                .get(physical_row_key.as_slice())
                .map_err(|error| storage_error("lookup indexed row", error))?
                .ok_or_else(|| {
                    Error::new(
                        "E_STORAGE",
                        format!(
                            "{} references a missing row {row_id}",
                            definition.description(table)
                        ),
                    )
                })?;
            let row = metadata.decode_source_row(&table.name, row_id, stored_row.value())?;
            let indexed = definition.project(metadata, table, &row)?.ok_or_else(|| {
                Error::new(
                    "E_STORAGE",
                    format!(
                        "{} has a posting for excluded row {row_id}",
                        definition.description(table)
                    ),
                )
            })?;
            let expected = encode_index_key(
                metadata,
                definition.id(),
                &indexed,
                row_id,
                self.committed.layout.index,
            )?;
            if key != expected.as_slice() {
                return Err(Error::new(
                    "E_STORAGE",
                    format!(
                        "{} does not match source row {row_id}",
                        definition.description(table)
                    ),
                ));
            }
            let unique = definition.is_unique(table);
            let prefix = &key[..key.len() - 8];
            if let PostingDefinition::Index(index) = definition
                && unique
                && previous_unique_prefix.as_deref() == Some(prefix)
            {
                return Err(Error::new(
                    "E_STORAGE",
                    format!(
                        "unique index '{} ({})' contains duplicate values",
                        table.name,
                        index.display_shape()
                    ),
                ));
            }
            previous_unique_prefix = unique.then(|| prefix.to_vec());
            profile.index_entries_checked = profile.index_entries_checked.saturating_add(1);
            profile.index_key_bytes = profile
                .index_key_bytes
                .saturating_add(u64::try_from(physical_key.len()).unwrap_or(u64::MAX));
            profile.working_peak_bytes = profile.working_peak_bytes.max(
                physical_key
                    .len()
                    .saturating_add(stored_row.value().len())
                    .saturating_add(physical_row_key.len())
                    .saturating_add(expected.len()),
            );
        }
        if profile.index_entries_checked != expected_index_entries {
            return Err(Error::new(
                "E_STORAGE",
                format!(
                    "secondary index cardinality mismatch: expected {expected_index_entries}, found {}",
                    profile.index_entries_checked
                ),
            ));
        }
        Ok(profile)
    }

    fn load_bounded_view(&self) -> Result<BoundedViewLoad> {
        let total_started = Instant::now();
        let mut profile = StorageOpenProfile {
            bounded_view: true,
            ..StorageOpenProfile::default()
        };
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin redb read transaction", error))?;
        let meta_started = Instant::now();
        let (meta, layout, generation) = {
            let table = transaction
                .open_table(META)
                .map_err(|error| storage_error("open meta table", error))?;
            read_meta(&table)?
        };
        profile.meta_micros = elapsed_micros(meta_started);
        if !layout.supports_bounded_reads() {
            return Err(Error::new(
                "E_STORAGE",
                "bounded reads require storage format 5 through 13",
            ));
        }
        validate_generation_state(&transaction, &meta, layout, generation)?;

        let catalog_started = Instant::now();
        let (entries, catalog_canonical) = match generation.active {
            GenerationRef::Legacy0 => {
                let table = transaction
                    .open_table(CATALOG)
                    .map_err(|error| storage_error("open catalog table", error))?;
                read_catalog_table(&table, layout, None)?
            }
            GenerationRef::Generated(id) => {
                let table = transaction
                    .open_table(GENERATION_CATALOG)
                    .map_err(|error| storage_error("open generation catalog table", error))?;
                read_catalog_table(&table, layout, Some(id))?
            }
        };
        profile.catalog_micros = elapsed_micros(catalog_started);
        profile.catalog_entries = entries.len();

        // Opening the physical tables proves that the expected Legacy0 table
        // definitions exist without traversing their entries.
        let rows_started = Instant::now();
        match generation.active {
            GenerationRef::Legacy0 => {
                transaction
                    .open_table(ROWS)
                    .map_err(|error| storage_error("open rows table", error))?;
            }
            GenerationRef::Generated(_) => {
                transaction
                    .open_table(GENERATION_ROWS)
                    .map_err(|error| storage_error("open generation rows table", error))?;
            }
        }
        profile.rows_micros = elapsed_micros(rows_started);
        let indexes_started = Instant::now();
        match generation.active {
            GenerationRef::Legacy0 => {
                transaction
                    .open_table(SECONDARY_INDEX)
                    .map_err(|error| storage_error("open secondary index table", error))?;
            }
            GenerationRef::Generated(_) => {
                transaction
                    .open_table(GENERATION_INDEX)
                    .map_err(|error| storage_error("open generation index table", error))?;
            }
        }
        profile.indexes_micros = elapsed_micros(indexes_started);

        let migrations_started = Instant::now();
        let migrations = {
            let table = transaction
                .open_table(MIGRATION_LEDGER)
                .map_err(|error| storage_error("open migration ledger table", error))?;
            let mut migrations = Vec::new();
            for (expected, entry) in table
                .iter()
                .map_err(|error| storage_error("iterate migration ledger", error))?
                .enumerate()
            {
                let (sequence, value) =
                    entry.map_err(|error| storage_error("read migration ledger entry", error))?;
                if sequence.value() != expected as u64 {
                    return Err(Error::new(
                        "E_STORAGE",
                        "migration ledger sequence is not contiguous",
                    ));
                }
                migrations.push(decode_migration_entry(value.value())?);
            }
            migrations
        };
        profile.migrations_micros = elapsed_micros(migrations_started);
        profile.migration_entries = migrations.len();

        let receipts_started = Instant::now();
        let receipts = if transaction
            .list_tables()
            .map_err(|error| storage_error("list redb tables", error))?
            .any(|table| table.name() == IDEMPOTENCY_RECEIPTS.name())
        {
            let table = transaction
                .open_table(IDEMPOTENCY_RECEIPTS)
                .map_err(|error| storage_error("open idempotency receipt table", error))?;
            let mut receipts = ReceiptMap::new();
            let mut stored_bytes = 0_usize;
            for entry in table
                .iter()
                .map_err(|error| storage_error("iterate idempotency receipts", error))?
            {
                let (key, value) =
                    entry.map_err(|error| storage_error("read idempotency receipt", error))?;
                let key = String::from_utf8(key.value().to_vec()).map_err(|error| {
                    Error::new(
                        "E_STORAGE",
                        format!("idempotency key is not UTF-8: {error}"),
                    )
                })?;
                let value = value.value();
                if value.len() > MAX_IDEMPOTENCY_RECEIPT_BYTES {
                    return Err(Error::new(
                        "E_STORAGE",
                        "stored idempotency receipt exceeds the supported encoded size",
                    ));
                }
                stored_bytes = stored_bytes
                    .checked_add(value.len())
                    .ok_or_else(|| Error::new("E_STORAGE", "idempotency receipt size overflow"))?;
                if stored_bytes > MAX_IDEMPOTENCY_TOTAL_BYTES {
                    return Err(Error::new(
                        "E_STORAGE",
                        "stored idempotency receipt total exceeds the supported limit",
                    ));
                }
                if receipts
                    .insert(key, decode_receipt(value, layout.receipt)?)
                    .is_some()
                {
                    return Err(Error::new("E_STORAGE", "duplicate idempotency receipt key"));
                }
            }
            profile.receipt_bytes = u64::try_from(stored_bytes).unwrap_or(u64::MAX);
            receipts
        } else {
            ReceiptMap::new()
        };
        profile.receipts_micros = elapsed_micros(receipts_started);
        profile.receipt_entries = receipts.len();

        let construct_started = Instant::now();
        let metadata = Arc::new(Database::from_durable(
            meta.clone(),
            entries,
            Vec::new(),
            migrations,
        )?);
        profile.database_construct_micros = elapsed_micros(construct_started);
        let validation_started = Instant::now();
        validate_receipts(&receipts, metadata.sequence)?;
        layout.validate_required_state(&metadata, &receipts)?;
        profile.validation_micros = elapsed_micros(validation_started);
        profile.total_micros = elapsed_micros(total_started);
        let committed = DurableHead {
            layout,
            meta,
            catalog_canonical,
            generation,
            journal: read_journal_state_and_validate(
                &transaction,
                &metadata.durable_meta(),
                layout,
            )?,
        };
        let source: Arc<dyn TypedRowSource> = Arc::new(RedbReadSource::new(
            transaction,
            metadata.clone(),
            generation.active,
            layout.index,
        ));
        Ok((metadata, receipts, committed, source, profile))
    }

    fn load(&self) -> Result<(Database, ReceiptMap, PreparedState, StorageOpenProfile)> {
        let total_started = Instant::now();
        let mut profile = StorageOpenProfile::default();
        let meta_started = Instant::now();
        let transaction = self
            .database
            .begin_read()
            .map_err(|error| storage_error("begin redb read transaction", error))?;
        let (meta, layout, generation) = {
            let table = transaction
                .open_table(META)
                .map_err(|error| storage_error("open meta table", error))?;
            read_meta(&table)?
        };
        profile.meta_micros = elapsed_micros(meta_started);
        let catalog_started = Instant::now();
        validate_generation_state(&transaction, &meta, layout, generation)?;
        let (entries, stored_catalog) = match generation.active {
            GenerationRef::Legacy0 => {
                let table = transaction
                    .open_table(CATALOG)
                    .map_err(|error| storage_error("open catalog table", error))?;
                read_complete_catalog_table(&table, layout, None)?
            }
            GenerationRef::Generated(id) => {
                let table = transaction
                    .open_table(GENERATION_CATALOG)
                    .map_err(|error| storage_error("open generation catalog table", error))?;
                read_complete_catalog_table(&table, layout, Some(id))?
            }
        };
        profile.catalog_micros = elapsed_micros(catalog_started);
        profile.catalog_entries = stored_catalog.len();
        let rows_started = Instant::now();
        let (rows, stored_rows) = match generation.active {
            GenerationRef::Legacy0 => {
                let table = transaction
                    .open_table(ROWS)
                    .map_err(|error| storage_error("open rows table", error))?;
                read_complete_rows_table(&table, None)?
            }
            GenerationRef::Generated(id) => {
                let table = transaction
                    .open_table(GENERATION_ROWS)
                    .map_err(|error| storage_error("open generation rows table", error))?;
                read_complete_rows_table(&table, Some(id))?
            }
        };
        profile.rows_micros = elapsed_micros(rows_started);
        profile.row_entries = stored_rows.len();
        profile.row_bytes = map_bytes(&stored_rows);
        let indexes_started = Instant::now();
        let stored_indexes = match generation.active {
            GenerationRef::Legacy0 => {
                let table = transaction
                    .open_table(SECONDARY_INDEX)
                    .map_err(|error| storage_error("open secondary index table", error))?;
                read_complete_index_table(&table, layout, None)?
            }
            GenerationRef::Generated(id) => {
                let table = transaction
                    .open_table(GENERATION_INDEX)
                    .map_err(|error| storage_error("open generation index table", error))?;
                read_complete_index_table(&table, layout, Some(id))?
            }
        };
        profile.indexes_micros = elapsed_micros(indexes_started);
        profile.index_entries = stored_indexes.len();
        profile.index_key_bytes = set_bytes(&stored_indexes);
        let migrations_started = Instant::now();
        let (migrations, stored_migrations) = {
            let table = transaction
                .open_table(MIGRATION_LEDGER)
                .map_err(|error| storage_error("open migration ledger table", error))?;
            let mut migrations = Vec::new();
            let mut stored = BTreeMap::new();
            for (expected, entry) in table
                .iter()
                .map_err(|error| storage_error("iterate migration ledger", error))?
                .enumerate()
            {
                let (sequence, value) =
                    entry.map_err(|error| storage_error("read migration ledger entry", error))?;
                let sequence = sequence.value();
                if sequence != expected as u64 {
                    return Err(Error::new(
                        "E_STORAGE",
                        "migration ledger sequence is not contiguous",
                    ));
                }
                let value = value.value().to_vec();
                migrations.push(decode_migration_entry(&value)?);
                stored.insert(sequence, value);
            }
            (migrations, stored)
        };
        profile.migrations_micros = elapsed_micros(migrations_started);
        profile.migration_entries = stored_migrations.len();
        let receipts_started = Instant::now();
        let (receipts, stored_receipts) = if transaction
            .list_tables()
            .map_err(|error| storage_error("list redb tables", error))?
            .any(|table| table.name() == IDEMPOTENCY_RECEIPTS.name())
        {
            let table = transaction
                .open_table(IDEMPOTENCY_RECEIPTS)
                .map_err(|error| storage_error("open idempotency receipt table", error))?;
            let mut receipts = ReceiptMap::new();
            let mut stored = BTreeMap::new();
            let mut stored_bytes = 0usize;
            for entry in table
                .iter()
                .map_err(|error| storage_error("iterate idempotency receipts", error))?
            {
                let (key, value) =
                    entry.map_err(|error| storage_error("read idempotency receipt", error))?;
                let key_bytes = key.value().to_vec();
                let key = String::from_utf8(key_bytes.clone()).map_err(|error| {
                    Error::new(
                        "E_STORAGE",
                        format!("idempotency key is not UTF-8: {error}"),
                    )
                })?;
                let value = value.value().to_vec();
                if value.len() > MAX_IDEMPOTENCY_RECEIPT_BYTES {
                    return Err(Error::new(
                        "E_STORAGE",
                        "stored idempotency receipt exceeds the supported encoded size",
                    ));
                }
                stored_bytes = stored_bytes
                    .checked_add(value.len())
                    .ok_or_else(|| Error::new("E_STORAGE", "idempotency receipt size overflow"))?;
                if stored_bytes > MAX_IDEMPOTENCY_TOTAL_BYTES {
                    return Err(Error::new(
                        "E_STORAGE",
                        "stored idempotency receipt total exceeds the supported limit",
                    ));
                }
                let receipt = decode_receipt(&value, layout.receipt)?;
                if receipts.insert(key, receipt).is_some() {
                    return Err(Error::new("E_STORAGE", "duplicate idempotency receipt key"));
                }
                stored.insert(key_bytes, value);
            }
            (receipts, stored)
        } else {
            (ReceiptMap::new(), BTreeMap::new())
        };
        profile.receipts_micros = elapsed_micros(receipts_started);
        profile.receipt_entries = stored_receipts.len();
        profile.receipt_bytes = map_bytes(&stored_receipts);
        let construct_started = Instant::now();
        let database = Database::from_durable(meta.clone(), entries, rows, migrations)?;
        profile.database_construct_micros = elapsed_micros(construct_started);
        let validation_started = Instant::now();
        if !layout.supports_production_scalars() {
            database.ensure_legacy_scalars()?;
            ensure_legacy_receipts(&receipts)?;
        }
        validate_receipts(&receipts, database.sequence)?;
        layout.validate_required_state(&database, &receipts)?;
        if layout.format == LEGACY_STORAGE_FORMAT_VERSION && !receipts.is_empty() {
            return Err(Error::new(
                "E_STORAGE",
                "storage format 1 must not contain idempotency receipts",
            ));
        }
        let expected_indexes = database
            .durable_secondary_indexes()?
            .into_iter()
            .map(|(index_id, value, row_id)| {
                encode_index_key(&database, index_id, &value, row_id, layout.index)
            })
            .collect::<Result<BTreeSet<_>>>()?;
        if stored_indexes != expected_indexes {
            return Err(Error::new(
                "E_STORAGE",
                "durable secondary indexes do not match the stored rows and catalog",
            ));
        }
        profile.validation_micros = elapsed_micros(validation_started);
        let committed_layout = StorageLayout {
            catalog: layout.catalog.max(CATALOG_CODEC_VERSION),
            ..layout
        };
        let journal = read_journal_state_and_validate(&transaction, &meta, layout)?;
        let committed = PreparedState {
            layout: committed_layout,
            generation,
            meta,
            catalog: stored_catalog,
            rows: stored_rows,
            secondary_indexes: stored_indexes,
            migrations: stored_migrations,
            receipts: stored_receipts,
            journal,
        };
        profile.total_micros = elapsed_micros(total_started);
        Ok((database, receipts, committed, profile))
    }
}

struct PreparedState {
    layout: StorageLayout,
    generation: GenerationState,
    meta: DurableMeta,
    catalog: BTreeMap<Vec<u8>, Vec<u8>>,
    rows: BTreeMap<Vec<u8>, Vec<u8>>,
    secondary_indexes: BTreeSet<Vec<u8>>,
    migrations: BTreeMap<u64, Vec<u8>>,
    receipts: BTreeMap<Vec<u8>, Vec<u8>>,
    journal: Option<JournalState>,
}

impl PreparedState {
    fn new(database: &Database, receipts: &ReceiptMap, layout: StorageLayout) -> Result<Self> {
        let generation = if layout.supports_generation_envelope() {
            GenerationState::initial()
        } else {
            GenerationState::legacy()
        };
        Self::new_in_generation(database, receipts, layout, generation)
    }

    fn new_in_generation(
        database: &Database,
        receipts: &ReceiptMap,
        layout: StorageLayout,
        generation: GenerationState,
    ) -> Result<Self> {
        if !layout.supports_production_scalars() {
            database.ensure_legacy_scalars()?;
            ensure_legacy_receipts(receipts)?;
        }
        let mut catalog = BTreeMap::new();
        for entry in database.durable_catalog_entries() {
            catalog.insert(
                encode_catalog_key(entry.kind_tag(), entry.stable_id()),
                encode_catalog_entry(&entry, layout.catalog)?,
            );
        }
        let rows = database
            .durable_rows_with_codec(layout.value)?
            .into_iter()
            .map(|(table_id, row_id, value)| (encode_row_key(table_id, row_id), value))
            .collect::<BTreeMap<_, _>>();
        let secondary_indexes = database
            .durable_secondary_indexes()?
            .into_iter()
            .map(|(index_id, value, row_id)| {
                encode_index_key(database, index_id, &value, row_id, layout.index)
            })
            .collect::<Result<BTreeSet<_>>>()?;
        let migrations = database
            .durable_migrations()
            .iter()
            .enumerate()
            .map(|(sequence, entry)| {
                Ok((
                    u64::try_from(sequence).map_err(|_| {
                        Error::new("E_LIMIT", "migration ledger sequence exhausted")
                    })?,
                    encode_migration_entry(entry)?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let receipts = receipts
            .iter()
            .map(|(key, receipt)| {
                Ok((
                    key.as_bytes().to_vec(),
                    encode_receipt(receipt, layout.receipt)?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        Ok(Self {
            layout,
            generation,
            meta: database.durable_meta(),
            catalog,
            rows,
            secondary_indexes,
            migrations,
            receipts,
            journal: None,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PreparedDelta {
    previous_layout: StorageLayout,
    layout: StorageLayout,
    generation: GenerationState,
    expected_meta: Option<(DurableMeta, StorageLayout, GenerationState)>,
    meta: DurableMeta,
    catalog: BytesDelta,
    rows: BytesDelta,
    secondary_indexes: SetDelta,
    migrations: LedgerDelta,
    receipts: BytesDelta,
}

impl PreparedDelta {
    #[cfg(test)]
    fn new(previous: &Database, database: &Database) -> Result<Self> {
        let previous = PreparedState::new(previous, &ReceiptMap::new(), StorageLayout::legacy(1))?;
        let next = PreparedState::new(database, &ReceiptMap::new(), StorageLayout::legacy(1))?;
        Ok(Self::between(&previous, &next))
    }

    fn incremental(
        previous: &Database,
        previous_receipts: &ReceiptMap,
        database: &Database,
        committed: &DurableHead,
        receipts: &ReceiptMap,
        write_set: &LogicalWriteSet,
    ) -> Result<Self> {
        let layout = committed.layout;
        if !layout.supports_production_scalars() {
            database.ensure_legacy_scalars()?;
            ensure_legacy_receipts(receipts)?;
        }
        if committed.meta != previous.durable_meta() {
            return Err(Error::new(
                "E_STORAGE",
                "cached durable head does not match the incremental base state",
            ));
        }

        let mut catalog = BytesDelta::default();
        for (table, (expected_before, expected_after)) in &write_set.table_watermarks {
            let before = previous.durable_table_catalog_entry(table)?;
            let after = database.durable_table_catalog_entry(table)?;
            let (DurableCatalogEntry::Table(before_table), DurableCatalogEntry::Table(after_table)) =
                (&before, &after)
            else {
                unreachable!("table catalog lookup returns a table entry")
            };
            if before_table.id != after_table.id
                || before_table.next_row_id != *expected_before
                || after_table.next_row_id != *expected_after
            {
                return Err(Error::new(
                    "E_STORAGE",
                    format!("table '{table}' watermark does not match its incremental write set"),
                ));
            }
            let key = encode_catalog_key(after.kind_tag(), after.stable_id());
            let expected = encode_catalog_entry(&before, layout.catalog)?;
            let value = encode_catalog_entry(&after, layout.catalog)?;
            if expected != value {
                catalog.writes.push(BytesWrite {
                    key,
                    expected: Some(expected),
                    value,
                });
            }
        }

        for (id, (expected_before, expected_after)) in &write_set.sequence_counters {
            let before = previous.durable_sequence_catalog_entry(*id)?;
            let after = database.durable_sequence_catalog_entry(*id)?;
            let (
                DurableCatalogEntry::Sequence(before_sequence),
                DurableCatalogEntry::Sequence(after_sequence),
            ) = (&before, &after)
            else {
                unreachable!()
            };
            if before_sequence.id != after_sequence.id
                || before_sequence.name != after_sequence.name
                || before_sequence.start != after_sequence.start
                || before_sequence.next != *expected_before
                || after_sequence.next != *expected_after
            {
                return Err(Error::new(
                    "E_STORAGE",
                    "sequence counter does not match its incremental write set",
                ));
            }
            let expected = encode_catalog_entry(&before, layout.catalog)?;
            let value = encode_catalog_entry(&after, layout.catalog)?;
            if expected != value {
                catalog.writes.push(BytesWrite {
                    key: encode_catalog_key(after.kind_tag(), after.stable_id()),
                    expected: Some(expected),
                    value,
                });
            }
        }

        let mut rows = BytesDelta::default();
        for ((table, row_id), change) in &write_set.rows {
            let before = change
                .before
                .as_ref()
                .map(|row| {
                    previous
                        .durable_row_with_codec(table, row, layout.value)
                        .map(|(table_id, bytes)| (table_id, row.id, bytes))
                })
                .transpose()?;
            let after = change
                .after
                .as_ref()
                .map(|row| {
                    database
                        .durable_row_with_codec(table, row, layout.value)
                        .map(|(table_id, bytes)| (table_id, row.id, bytes))
                })
                .transpose()?;
            let table_id = before
                .as_ref()
                .map(|entry| entry.0)
                .or_else(|| after.as_ref().map(|entry| entry.0))
                .expect("coalesced row changes retain one image");
            if before
                .as_ref()
                .is_some_and(|entry| entry.0 != table_id || entry.1 != *row_id)
                || after
                    .as_ref()
                    .is_some_and(|entry| entry.0 != table_id || entry.1 != *row_id)
            {
                return Err(Error::new(
                    "E_STORAGE",
                    format!("row '{table}.{row_id}' does not match its incremental key"),
                ));
            }
            let key = encode_row_key(table_id, *row_id);
            match (before.as_ref(), after.as_ref()) {
                (Some(before), Some(after)) if before.2 == after.2 => {}
                (Some(before), Some(after)) => rows.writes.push(BytesWrite {
                    key,
                    expected: Some(before.2.clone()),
                    value: after.2.clone(),
                }),
                (None, Some(after)) => rows.writes.push(BytesWrite {
                    key,
                    expected: None,
                    value: after.2.clone(),
                }),
                (Some(before), None) => rows.deletes.push(BytesDelete {
                    key,
                    expected: before.2.clone(),
                }),
                (None, None) => unreachable!("empty row changes are removed during coalescing"),
            }
        }

        let mut secondary_deletes = Vec::new();
        let mut secondary_inserts = Vec::new();
        for ((index_id, _, row_id), change) in &write_set.index_entries {
            if change.index_id != *index_id || change.row_id != *row_id {
                return Err(Error::new(
                    "E_STORAGE",
                    "index entry does not match its incremental write-set key",
                ));
            }
            let key = encode_index_key(database, *index_id, &change.value, *row_id, layout.index)?;
            match (change.before, change.after) {
                (true, false) => secondary_deletes.push(key),
                (false, true) => secondary_inserts.push(key),
                _ => {
                    return Err(Error::new(
                        "E_STORAGE",
                        "unchanged index entry remained in incremental write set",
                    ));
                }
            }
        }

        let mut receipt_delta = BytesDelta::default();
        for key in &write_set.receipt_keys {
            let before = previous_receipts
                .get(key)
                .map(|receipt| encode_receipt(receipt, layout.receipt))
                .transpose()?;
            let after = receipts
                .get(key)
                .map(|receipt| encode_receipt(receipt, layout.receipt))
                .transpose()?;
            match (before, after) {
                (Some(expected), Some(value)) if expected == value => {}
                (Some(expected), Some(value)) => receipt_delta.writes.push(BytesWrite {
                    key: key.as_bytes().to_vec(),
                    expected: Some(expected),
                    value,
                }),
                (None, Some(value)) => receipt_delta.writes.push(BytesWrite {
                    key: key.as_bytes().to_vec(),
                    expected: None,
                    value,
                }),
                (Some(expected), None) => receipt_delta.deletes.push(BytesDelete {
                    key: key.as_bytes().to_vec(),
                    expected,
                }),
                (None, None) => {}
            }
        }

        Ok(Self {
            previous_layout: layout,
            layout,
            generation: committed.generation,
            expected_meta: Some((
                committed.meta.clone(),
                committed.layout,
                committed.generation,
            )),
            meta: database.durable_meta(),
            catalog,
            rows,
            secondary_indexes: SetDelta {
                deletes: secondary_deletes,
                inserts: secondary_inserts,
            },
            migrations: LedgerDelta::default(),
            receipts: receipt_delta,
        })
    }

    fn between(previous: &PreparedState, next: &PreparedState) -> Self {
        Self {
            previous_layout: previous.layout,
            layout: next.layout,
            generation: next.generation,
            expected_meta: next
                .layout
                .has_header()
                .then(|| (previous.meta.clone(), previous.layout, previous.generation)),
            meta: next.meta.clone(),
            catalog: BytesDelta::between(&previous.catalog, &next.catalog),
            rows: BytesDelta::between(&previous.rows, &next.rows),
            secondary_indexes: SetDelta::between(
                &previous.secondary_indexes,
                &next.secondary_indexes,
            ),
            migrations: LedgerDelta::between(&previous.migrations, &next.migrations),
            receipts: BytesDelta::between(&previous.receipts, &next.receipts),
        }
    }

    fn counts(&self) -> DeltaCounts {
        DeltaCounts {
            catalog_changes: self.catalog.change_count(),
            row_changes: self.rows.change_count(),
            index_changes: self.secondary_indexes.change_count(),
            migration_changes: self.migrations.change_count(),
            receipt_changes: self.receipts.change_count(),
            encoded_change_bytes: self
                .catalog
                .encoded_bytes()
                .saturating_add(self.rows.encoded_bytes())
                .saturating_add(self.secondary_indexes.encoded_bytes())
                .saturating_add(self.migrations.encoded_bytes())
                .saturating_add(self.receipts.encoded_bytes()),
        }
    }

    fn prepare_journal_append(&self, current: &JournalState) -> Result<JournalAppend> {
        let sequence = self.meta.sequence;
        if sequence
            != current
                .last_retained_sequence
                .unwrap_or(current.exported_sequence)
                .checked_add(1)
                .ok_or_else(|| Error::new("E_LIMIT", "backup journal sequence exhausted"))?
        {
            return Err(Error::new(
                "E_BACKUP_CHAIN",
                "backup journal sequence does not extend its durable head",
            ));
        }

        let counts = self.counts();
        let mut records = Vec::<(Vec<u8>, Vec<u8>)>::new();
        let mut ordinal = 0u64;
        let mut begin = Vec::new();
        begin.extend_from_slice(&sequence.to_be_bytes());
        push_journal_bytes(&mut begin, current.head_checksum.as_bytes())?;
        begin.extend_from_slice(&self.meta.schema_revision.to_be_bytes());
        begin.extend_from_slice(&self.meta.next_catalog_id.to_be_bytes());
        push_journal_bytes(&mut begin, self.meta.schema_hash.as_bytes())?;
        for count in [
            counts.catalog_changes,
            counts.row_changes,
            counts.migration_changes,
            counts.receipt_changes,
        ] {
            begin.extend_from_slice(&usize_u64(count).to_be_bytes());
        }
        if self.layout.has_header() {
            push_journal_bytes(
                &mut begin,
                &StorageHeader::encode_layout(self.previous_layout)?,
            )?;
        }
        push_journal_record(&mut records, sequence, &mut ordinal, 16, begin)?;
        if self.layout.has_header() && self.previous_layout != self.layout {
            let payload = encode_header_transition(self.previous_layout, self.layout)?;
            push_journal_record(&mut records, sequence, &mut ordinal, 26, payload)?;
        }

        append_bytes_journal_records(&mut records, sequence, &mut ordinal, 17, 18, &self.catalog)?;
        append_bytes_journal_records(&mut records, sequence, &mut ordinal, 19, 20, &self.rows)?;
        append_ledger_journal_records(&mut records, sequence, &mut ordinal, &self.migrations)?;
        append_bytes_journal_records(&mut records, sequence, &mut ordinal, 23, 24, &self.receipts)?;

        let mut digest = Sha256::new();
        digest.update(JOURNAL_COMMIT_DOMAIN);
        digest.update(current.head_checksum.as_bytes());
        for (key, value) in &records {
            digest.update(key);
            digest.update(value);
        }
        let commit_checksum = format!("sha256:{:x}", digest.finalize());
        push_journal_record(
            &mut records,
            sequence,
            &mut ordinal,
            25,
            commit_checksum.as_bytes().to_vec(),
        )?;
        let encoded_bytes = records.iter().try_fold(0u64, |total, (key, value)| {
            total
                .checked_add(usize_u64(key.len()))
                .and_then(|total| total.checked_add(usize_u64(value.len())))
                .ok_or_else(|| Error::new("E_LIMIT", "backup journal byte count overflow"))
        })?;
        let commit_count = current
            .commit_count
            .checked_add(1)
            .ok_or_else(|| Error::new("E_LIMIT", "backup journal commit count exhausted"))?;
        let expanded_bytes = current
            .expanded_bytes
            .checked_add(encoded_bytes)
            .ok_or_else(|| Error::new("E_LIMIT", "backup journal byte count overflow"))?;
        if commit_count > current.max_commits || expanded_bytes > current.max_bytes {
            return Err(Error::new(
                "E_BACKUP_JOURNAL_FULL",
                format!(
                    "backup journal capacity would be exceeded: retained commits {}/{}, bytes {}/{}; export the active chain before retrying",
                    current.commit_count,
                    current.max_commits,
                    current.expanded_bytes,
                    current.max_bytes
                ),
            ));
        }
        Ok(JournalAppend {
            state: JournalState {
                head_checksum: commit_checksum,
                first_retained_sequence: current.first_retained_sequence.or(Some(sequence)),
                last_retained_sequence: Some(sequence),
                commit_count,
                expanded_bytes,
                ..current.clone()
            },
            records,
            encoded_bytes,
        })
    }
}

fn append_bytes_journal_records(
    records: &mut Vec<(Vec<u8>, Vec<u8>)>,
    sequence: u64,
    ordinal: &mut u64,
    delete_kind: u8,
    write_kind: u8,
    delta: &BytesDelta,
) -> Result<()> {
    let mut deletes = delta.deletes.iter().collect::<Vec<_>>();
    deletes.sort_by(|left, right| left.key.cmp(&right.key));
    for entry in deletes {
        let mut payload = Vec::new();
        push_journal_bytes(&mut payload, &entry.key)?;
        push_journal_record(records, sequence, ordinal, delete_kind, payload)?;
    }
    let mut writes = delta.writes.iter().collect::<Vec<_>>();
    writes.sort_by(|left, right| left.key.cmp(&right.key));
    for entry in writes {
        let mut payload = Vec::new();
        push_journal_bytes(&mut payload, &entry.key)?;
        push_journal_bytes(&mut payload, &entry.value)?;
        push_journal_record(records, sequence, ordinal, write_kind, payload)?;
    }
    Ok(())
}

fn append_ledger_journal_records(
    records: &mut Vec<(Vec<u8>, Vec<u8>)>,
    sequence: u64,
    ordinal: &mut u64,
    delta: &LedgerDelta,
) -> Result<()> {
    for (key, _) in &delta.deletes {
        let mut payload = Vec::new();
        push_journal_bytes(&mut payload, &key.to_be_bytes())?;
        push_journal_record(records, sequence, ordinal, 21, payload)?;
    }
    for (key, _, value) in &delta.writes {
        let mut payload = Vec::new();
        push_journal_bytes(&mut payload, &key.to_be_bytes())?;
        push_journal_bytes(&mut payload, value)?;
        push_journal_record(records, sequence, ordinal, 22, payload)?;
    }
    Ok(())
}

fn push_journal_record(
    records: &mut Vec<(Vec<u8>, Vec<u8>)>,
    sequence: u64,
    ordinal: &mut u64,
    kind: u8,
    payload: Vec<u8>,
) -> Result<()> {
    let key = encode_journal_key(sequence, *ordinal);
    *ordinal = ordinal
        .checked_add(1)
        .ok_or_else(|| Error::new("E_LIMIT", "backup journal ordinal exhausted"))?;
    let mut value = Vec::with_capacity(7 + payload.len());
    value.extend_from_slice(JOURNAL_RECORD_MAGIC);
    value.extend_from_slice(&JOURNAL_CODEC_VERSION.to_be_bytes());
    value.push(kind);
    value.extend_from_slice(&payload);
    records.push((key.to_vec(), value));
    Ok(())
}

fn push_journal_bytes(output: &mut Vec<u8>, value: &[u8]) -> Result<()> {
    let len = u32::try_from(value.len())
        .map_err(|_| Error::new("E_LIMIT", "backup journal field exceeds u32"))?;
    output.extend_from_slice(&len.to_be_bytes());
    output.extend_from_slice(value);
    Ok(())
}

fn encode_journal_key(sequence: u64, ordinal: u64) -> [u8; 16] {
    let mut key = [0u8; 16];
    key[..8].copy_from_slice(&sequence.to_be_bytes());
    key[8..].copy_from_slice(&ordinal.to_be_bytes());
    key
}

fn decode_journal_key(key: &[u8]) -> Result<(u64, u64)> {
    if key.len() != 16 {
        return Err(Error::new("E_STORAGE", "invalid backup journal key length"));
    }
    Ok((
        u64::from_be_bytes(key[..8].try_into().expect("fixed slice")),
        u64::from_be_bytes(key[8..].try_into().expect("fixed slice")),
    ))
}

fn decode_journal_record(value: &[u8]) -> Result<(u8, &[u8])> {
    if value.len() < 7 || &value[..4] != JOURNAL_RECORD_MAGIC {
        return Err(Error::new(
            "E_STORAGE",
            "invalid backup journal record magic",
        ));
    }
    let version = u16::from_be_bytes(value[4..6].try_into().expect("fixed slice"));
    if version != JOURNAL_CODEC_VERSION {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported backup journal record codec {version}"),
        ));
    }
    Ok((value[6], &value[7..]))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct LedgerDelta {
    deletes: Vec<(u64, Vec<u8>)>,
    writes: Vec<(u64, Option<Vec<u8>>, Vec<u8>)>,
}

impl LedgerDelta {
    fn between(previous: &BTreeMap<u64, Vec<u8>>, next: &BTreeMap<u64, Vec<u8>>) -> Self {
        let deletes = previous
            .iter()
            .filter(|(key, _)| !next.contains_key(*key))
            .map(|(key, value)| (*key, value.clone()))
            .collect();
        let writes = next
            .iter()
            .filter_map(|(key, value)| match previous.get(key) {
                Some(previous) if previous == value => None,
                previous => Some((*key, previous.cloned(), value.clone())),
            })
            .collect();
        Self { deletes, writes }
    }

    fn change_count(&self) -> usize {
        self.deletes.len().saturating_add(self.writes.len())
    }

    fn encoded_bytes(&self) -> u64 {
        self.deletes
            .iter()
            .map(|(_, value)| usize_u64(value.len()).saturating_add(8))
            .chain(self.writes.iter().map(|(_, expected, value)| {
                expected
                    .as_ref()
                    .map_or(0, |bytes| usize_u64(bytes.len()))
                    .saturating_add(usize_u64(value.len()))
                    .saturating_add(8)
            }))
            .fold(0, u64::saturating_add)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BytesDelta {
    deletes: Vec<BytesDelete>,
    writes: Vec<BytesWrite>,
}

#[derive(Debug, PartialEq, Eq)]
struct BytesDelete {
    key: Vec<u8>,
    expected: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
struct BytesWrite {
    key: Vec<u8>,
    expected: Option<Vec<u8>>,
    value: Vec<u8>,
}

impl BytesDelta {
    fn change_count(&self) -> usize {
        self.deletes.len().saturating_add(self.writes.len())
    }

    fn encoded_bytes(&self) -> u64 {
        self.deletes
            .iter()
            .map(|entry| usize_u64(entry.key.len()).saturating_add(usize_u64(entry.expected.len())))
            .chain(self.writes.iter().map(|entry| {
                usize_u64(entry.key.len())
                    .saturating_add(
                        entry
                            .expected
                            .as_ref()
                            .map_or(0, |bytes| usize_u64(bytes.len())),
                    )
                    .saturating_add(usize_u64(entry.value.len()))
            }))
            .fold(0, u64::saturating_add)
    }
}

impl BytesDelta {
    fn between(previous: &BTreeMap<Vec<u8>, Vec<u8>>, next: &BTreeMap<Vec<u8>, Vec<u8>>) -> Self {
        let deletes = previous
            .iter()
            .filter(|(key, _)| !next.contains_key(*key))
            .map(|(key, value)| BytesDelete {
                key: key.clone(),
                expected: value.clone(),
            })
            .collect();
        let writes = next
            .iter()
            .filter_map(|(key, value)| match previous.get(key) {
                Some(previous) if previous == value => None,
                previous => Some(BytesWrite {
                    key: key.clone(),
                    expected: previous.cloned(),
                    value: value.clone(),
                }),
            })
            .collect();
        Self { deletes, writes }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SetDelta {
    deletes: Vec<Vec<u8>>,
    inserts: Vec<Vec<u8>>,
}

impl SetDelta {
    fn between(previous: &BTreeSet<Vec<u8>>, next: &BTreeSet<Vec<u8>>) -> Self {
        Self {
            deletes: previous.difference(next).cloned().collect(),
            inserts: next.difference(previous).cloned().collect(),
        }
    }

    fn change_count(&self) -> usize {
        self.deletes.len().saturating_add(self.inserts.len())
    }

    fn encoded_bytes(&self) -> u64 {
        self.deletes
            .iter()
            .chain(&self.inserts)
            .map(|key| usize_u64(key.len()))
            .fold(0, u64::saturating_add)
    }
}

fn generation_bytes_delta(delta: &BytesDelta, generation: u64) -> Result<BytesDelta> {
    Ok(BytesDelta {
        deletes: delta
            .deletes
            .iter()
            .map(|entry| {
                Ok(BytesDelete {
                    key: encode_generation_key(generation, &entry.key)?,
                    expected: entry.expected.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?,
        writes: delta
            .writes
            .iter()
            .map(|entry| {
                Ok(BytesWrite {
                    key: encode_generation_key(generation, &entry.key)?,
                    expected: entry.expected.clone(),
                    value: entry.value.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?,
    })
}

fn generation_set_delta(delta: &SetDelta, generation: u64) -> Result<SetDelta> {
    Ok(SetDelta {
        deletes: delta
            .deletes
            .iter()
            .map(|key| encode_generation_key(generation, key))
            .collect::<Result<Vec<_>>>()?,
        inserts: delta
            .inserts
            .iter()
            .map(|key| encode_generation_key(generation, key))
            .collect::<Result<Vec<_>>>()?,
    })
}

fn apply_journal_append(
    transaction: &redb::WriteTransaction,
    expected: &JournalState,
    append: &JournalAppend,
) -> Result<()> {
    let mut state_table = transaction
        .open_table(BACKUP_CHAIN_STATE)
        .map_err(|error| storage_error("open backup chain state table", error))?;
    let stored = state_table
        .get(JOURNAL_STATE_KEY)
        .map_err(|error| storage_error("read expected backup chain state", error))?
        .ok_or_else(|| Error::new("E_STORAGE", "active backup chain state disappeared"))?;
    let actual = decode_journal_state(stored.value())?;
    drop(stored);
    if &actual != expected {
        return Err(Error::new(
            "E_STORAGE",
            "backup chain state changed before journal commit",
        ));
    }
    let mut journal = transaction
        .open_table(BACKUP_JOURNAL)
        .map_err(|error| storage_error("open backup journal table", error))?;
    for (key, value) in &append.records {
        if journal
            .get(key.as_slice())
            .map_err(|error| storage_error("read expected backup journal record", error))?
            .is_some()
        {
            return Err(Error::new(
                "E_STORAGE",
                "backup journal key is already occupied",
            ));
        }
        journal
            .insert(key.as_slice(), value.as_slice())
            .map_err(|error| storage_error("append backup journal record", error))?;
    }
    let encoded = encode_journal_state(&append.state)?;
    state_table
        .insert(JOURNAL_STATE_KEY, encoded.as_slice())
        .map_err(|error| storage_error("update backup chain state", error))?;
    Ok(())
}

fn apply_bytes_delta(
    table: &mut redb::Table<'_, &[u8], &[u8]>,
    delta: &BytesDelta,
    entry_name: &str,
) -> Result<()> {
    for deleted in &delta.deletes {
        let removed = table
            .remove(deleted.key.as_slice())
            .map_err(|error| storage_error(&format!("delete {entry_name}"), error))?;
        if removed.as_ref().map(|value| value.value()) != Some(deleted.expected.as_slice()) {
            return Err(Error::new(
                "E_STORAGE",
                format!("stored {entry_name} changed before incremental delete"),
            ));
        }
    }
    for write in &delta.writes {
        let replaced = table
            .insert(write.key.as_slice(), write.value.as_slice())
            .map_err(|error| storage_error(&format!("write {entry_name}"), error))?;
        if replaced.as_ref().map(|value| value.value().to_vec()) != write.expected {
            return Err(Error::new(
                "E_STORAGE",
                format!("stored {entry_name} changed before incremental write"),
            ));
        }
    }
    Ok(())
}

fn apply_ledger_delta(table: &mut redb::Table<'_, u64, &[u8]>, delta: &LedgerDelta) -> Result<()> {
    for (key, expected) in &delta.deletes {
        let removed = table
            .remove(*key)
            .map_err(|error| storage_error("delete migration ledger entry", error))?;
        if removed.as_ref().map(|value| value.value()) != Some(expected.as_slice()) {
            return Err(Error::new(
                "E_STORAGE",
                "stored migration ledger changed before incremental delete",
            ));
        }
    }
    for (key, expected, value) in &delta.writes {
        let replaced = table
            .insert(*key, value.as_slice())
            .map_err(|error| storage_error("write migration ledger entry", error))?;
        if replaced.as_ref().map(|value| value.value().to_vec()) != *expected {
            return Err(Error::new(
                "E_STORAGE",
                "stored migration ledger changed before incremental write",
            ));
        }
    }
    Ok(())
}

fn apply_set_delta(table: &mut redb::Table<'_, &[u8], u8>, delta: &SetDelta) -> Result<()> {
    for key in &delta.deletes {
        let removed = table
            .remove(key.as_slice())
            .map_err(|error| storage_error("delete secondary index entry", error))?;
        if removed.is_none() {
            return Err(Error::new(
                "E_STORAGE",
                "secondary index entry disappeared before incremental delete",
            ));
        }
    }
    for key in &delta.inserts {
        let replaced = table
            .insert(key.as_slice(), 0)
            .map_err(|error| storage_error("write secondary index entry", error))?;
        if replaced.is_some() {
            return Err(Error::new(
                "E_STORAGE",
                "secondary index entry appeared before incremental insert",
            ));
        }
    }
    Ok(())
}

fn write_meta(
    table: &mut redb::Table<'_, &str, &[u8]>,
    expected: Option<&(DurableMeta, StorageLayout, GenerationState)>,
    meta: &DurableMeta,
    layout: StorageLayout,
    generation: GenerationState,
) -> Result<()> {
    if let Some((expected_meta, expected_layout, expected_generation)) = expected {
        for (key, expected_value) in
            meta_entries(expected_meta, *expected_layout, *expected_generation)?
        {
            let actual = table
                .get(key)
                .map_err(|error| storage_error("read expected meta entry", error))?;
            if actual.as_ref().map(|value| value.value()) != Some(expected_value.as_slice()) {
                return Err(Error::new(
                    "E_STORAGE",
                    format!("stored meta entry '{key}' changed before incremental commit"),
                ));
            }
        }
    }
    if layout.has_header() {
        for key in LEGACY_COMPONENT_KEYS {
            table
                .remove(key)
                .map_err(|error| storage_error("remove legacy component metadata", error))?;
        }
    }
    for (key, value) in meta_entries(meta, layout, generation)? {
        table
            .insert(key, value.as_slice())
            .map_err(|error| storage_error("write meta entry", error))?;
    }
    Ok(())
}

fn meta_entries(
    meta: &DurableMeta,
    layout: StorageLayout,
    generation: GenerationState,
) -> Result<Vec<(&'static str, Vec<u8>)>> {
    let mut entries = vec![
        (FORMAT_KEY, layout.format.to_be_bytes().to_vec()),
        (CATALOG_CODEC_KEY, layout.catalog.to_be_bytes().to_vec()),
        (VALUE_CODEC_KEY, layout.value.to_be_bytes().to_vec()),
        (INDEX_KEY_CODEC_KEY, layout.index.to_be_bytes().to_vec()),
        (MIGRATION_CODEC_KEY, layout.migration.to_be_bytes().to_vec()),
        (RECEIPT_CODEC_KEY, layout.receipt.to_be_bytes().to_vec()),
        (SEQUENCE_KEY, meta.sequence.to_be_bytes().to_vec()),
        (
            SCHEMA_REVISION_KEY,
            meta.schema_revision.to_be_bytes().to_vec(),
        ),
        (
            NEXT_CATALOG_ID_KEY,
            meta.next_catalog_id.to_be_bytes().to_vec(),
        ),
        (SCHEMA_HASH_KEY, meta.schema_hash.as_bytes().to_vec()),
        (
            CURSOR_INSTANCE_ID_KEY,
            meta.cursor_instance_id.as_slice().to_vec(),
        ),
        (CURSOR_SECRET_KEY, meta.cursor_secret.as_slice().to_vec()),
    ];
    if layout.supports_generation_envelope() {
        entries.extend([
            (
                MAINTENANCE_CODEC_KEY,
                layout.maintenance.to_be_bytes().to_vec(),
            ),
            (
                ACTIVE_GENERATION_KEY,
                generation.active.encoded().to_be_bytes().to_vec(),
            ),
            (
                NEXT_GENERATION_ID_KEY,
                generation.next_id.to_be_bytes().to_vec(),
            ),
        ]);
    }
    if layout.supports_journal() {
        entries.push((JOURNAL_CODEC_KEY, layout.journal.to_be_bytes().to_vec()));
    }
    if layout.has_header() {
        entries.retain(|(key, _)| !LEGACY_COMPONENT_KEYS.contains(key));
        entries.push((
            STORAGE_HEADER_KEY,
            header::StorageHeader::encode_layout(layout)?,
        ));
    }
    Ok(entries)
}

fn read_meta(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<(DurableMeta, StorageLayout, GenerationState)> {
    let format_version = u32::from_be_bytes(read_fixed::<4>(table, FORMAT_KEY)?);
    let layout = read_storage_layout(table, format_version)?;
    let sequence = u64::from_be_bytes(read_fixed::<8>(table, SEQUENCE_KEY)?);
    let schema_revision = u64::from_be_bytes(read_fixed::<8>(table, SCHEMA_REVISION_KEY)?);
    let next_catalog_id = u64::from_be_bytes(read_fixed::<8>(table, NEXT_CATALOG_ID_KEY)?);
    let hash = read_bytes(table, SCHEMA_HASH_KEY)?;
    let schema_hash = String::from_utf8(hash)
        .map_err(|error| Error::new("E_STORAGE", format!("schema hash is not UTF-8: {error}")))?;
    let identity = if layout.supports_cursor_identity() {
        crate::pagination::CursorIdentity::from_bytes(
            read_fixed::<16>(table, CURSOR_INSTANCE_ID_KEY)?,
            read_fixed::<32>(table, CURSOR_SECRET_KEY)?,
        )
    } else {
        crate::pagination::CursorIdentity::generate()?
    };
    let generation = if layout.supports_generation_envelope() {
        let active = GenerationRef::from_encoded(u64::from_be_bytes(read_fixed::<8>(
            table,
            ACTIVE_GENERATION_KEY,
        )?));
        let next_id = u64::from_be_bytes(read_fixed::<8>(table, NEXT_GENERATION_ID_KEY)?);
        if next_id == 0 || matches!(active, GenerationRef::Generated(id) if id >= next_id) {
            return Err(Error::new(
                "E_STORAGE",
                "active/next generation metadata is contradictory",
            ));
        }
        GenerationState { active, next_id }
    } else {
        GenerationState::legacy()
    };
    Ok((
        DurableMeta {
            sequence,
            schema_revision,
            next_catalog_id,
            schema_hash,
            cursor_instance_id: *identity.instance_id(),
            cursor_secret: *identity.secret(),
        },
        layout,
        generation,
    ))
}

fn read_storage_layout(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    format_version: u32,
) -> Result<StorageLayout> {
    if format_version == CAPABILITY_STORAGE_FORMAT_VERSION {
        let bytes = table
            .get(STORAGE_HEADER_KEY)
            .map_err(|error| storage_error("read storage header", error))?
            .ok_or_else(|| {
                Error::new("E_STORAGE", "missing storage_header for capability storage")
            })?;
        let layout = header::StorageHeader::decode(bytes.value(), format_version)?.layout()?;
        for key in LEGACY_COMPONENT_KEYS {
            if table
                .get(key)
                .map_err(|error| storage_error("inspect legacy component metadata", error))?
                .is_some()
            {
                return Err(Error::new(
                    "E_STORAGE",
                    "storage_header has contradictory legacy component metadata",
                ));
            }
        }
        return Ok(layout);
    }
    // A header cannot be a silently ignored extension of a legacy format:
    // earlier readers would ignore its mandatory semantics. Validate directly
    // from the redb guard, before allocating or reading any business tables.
    if let Some(bytes) = table
        .get(STORAGE_HEADER_KEY)
        .map_err(|error| storage_error("read storage header", error))?
    {
        header::StorageHeader::decode(bytes.value(), format_version)?;
        return Err(Error::new(
            "E_STORAGE",
            "storage_header requires an explicitly upgraded physical format; this version does not support header installation",
        ));
    }
    let expected = StorageLayout::for_format(format_version)
        .ok_or_else(|| Error::new("E_STORAGE", format!("unsupported {FORMAT_KEY}")))?;
    let catalog_version = u16::from_be_bytes(read_fixed::<2>(table, CATALOG_CODEC_KEY)?);
    if !matches!(
        catalog_version,
        LEGACY_CATALOG_CODEC_VERSION
            | CATALOG_CODEC_VERSION
            | SCALAR_CATALOG_CODEC_VERSION
            | PRODUCTION_CATALOG_CODEC_VERSION
            | MAP_CATALOG_CODEC_VERSION
            | PARTIAL_CATALOG_CODEC_VERSION
            | REFERENCE_CATALOG_CODEC_VERSION
    ) || (expected.supports_production_scalars() && catalog_version != expected.catalog)
    {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported {CATALOG_CODEC_KEY}"),
        ));
    }
    let value = u16::from_be_bytes(read_fixed::<2>(table, VALUE_CODEC_KEY)?);
    let index = u16::from_be_bytes(read_fixed::<2>(table, INDEX_KEY_CODEC_KEY)?);
    if value != expected.value {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported {VALUE_CODEC_KEY}"),
        ));
    }
    if index != expected.index {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported {INDEX_KEY_CODEC_KEY}"),
        ));
    }
    let migration =
        read_optional_version(table, MIGRATION_CODEC_KEY)?.unwrap_or(MIGRATION_CODEC_VERSION);
    let receipt = read_optional_version(table, RECEIPT_CODEC_KEY)?.unwrap_or(RECEIPT_CODEC_VERSION);
    let maintenance = if expected.supports_generation_envelope() {
        u16::from_be_bytes(read_fixed::<2>(table, MAINTENANCE_CODEC_KEY)?)
    } else {
        0
    };
    let journal = if expected.supports_journal() {
        u16::from_be_bytes(read_fixed::<2>(table, JOURNAL_CODEC_KEY)?)
    } else {
        0
    };
    if migration != expected.migration {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported {MIGRATION_CODEC_KEY}"),
        ));
    }
    if receipt != expected.receipt {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported {RECEIPT_CODEC_KEY}"),
        ));
    }
    if maintenance != expected.maintenance {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported {MAINTENANCE_CODEC_KEY}"),
        ));
    }
    if journal != expected.journal {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported {JOURNAL_CODEC_KEY}"),
        ));
    }
    let layout = StorageLayout {
        format: format_version,
        catalog: catalog_version,
        value,
        index,
        migration,
        receipt,
        maintenance,
        journal,
        ..expected
    };
    Ok(layout)
}

fn read_optional_version(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> Result<Option<u16>> {
    table
        .get(key)
        .map_err(|error| storage_error("read meta entry", error))?
        .map(|value| {
            value
                .value()
                .try_into()
                .map(u16::from_be_bytes)
                .map_err(|_| {
                    Error::new(
                        "E_STORAGE",
                        format!("invalid byte length for meta key '{key}'"),
                    )
                })
        })
        .transpose()
}

fn encode_journal_state(state: &JournalState) -> Result<Vec<u8>> {
    validate_journal_state(state, None)?;
    let payload = serde_json::to_vec(state).map_err(|error| {
        Error::new("E_STORAGE", format!("encode backup journal state: {error}"))
    })?;
    let mut encoded = Vec::with_capacity(6 + payload.len());
    encoded.extend_from_slice(JOURNAL_STATE_MAGIC);
    encoded.extend_from_slice(&JOURNAL_CODEC_VERSION.to_be_bytes());
    encoded.extend_from_slice(&payload);
    Ok(encoded)
}

fn validate_journal_config(
    config: &crate::backup::incremental::BackupJournalConfig,
    sequence: u64,
) -> Result<()> {
    use crate::backup::incremental::{HARD_JOURNAL_MAX_BYTES, HARD_JOURNAL_MAX_COMMITS};

    if config.chain_id.is_empty()
        || config.chain_id.len() > JOURNAL_CHAIN_ID_MAX_BYTES
        || config.chain_id.chars().any(char::is_control)
    {
        return Err(Error::new(
            "E_BACKUP_CHAIN",
            "backup chain ID must contain 1..256 non-control UTF-8 bytes",
        ));
    }
    if config.baseline_sequence != sequence {
        return Err(Error::new(
            "E_BACKUP_CHAIN",
            format!(
                "baseline sequence {} does not match database sequence {sequence}",
                config.baseline_sequence
            ),
        ));
    }
    if !is_canonical_sha256(&config.baseline_checksum) {
        return Err(Error::new(
            "E_BACKUP_CHAIN",
            "baseline checksum must use canonical sha256:<lowercase-hex>",
        ));
    }
    if config.max_commits == 0
        || config.max_commits > HARD_JOURNAL_MAX_COMMITS
        || config.max_bytes == 0
        || config.max_bytes > HARD_JOURNAL_MAX_BYTES
    {
        return Err(Error::new(
            "E_LIMIT",
            format!(
                "backup journal limits must be within 1..={HARD_JOURNAL_MAX_COMMITS} commits and 1..={HARD_JOURNAL_MAX_BYTES} bytes"
            ),
        ));
    }
    Ok(())
}

fn decode_journal_state(value: &[u8]) -> Result<JournalState> {
    if value.len() < 6 || &value[..4] != JOURNAL_STATE_MAGIC {
        return Err(Error::new(
            "E_STORAGE",
            "invalid backup journal state magic",
        ));
    }
    let version = u16::from_be_bytes(value[4..6].try_into().expect("fixed slice"));
    if version != JOURNAL_CODEC_VERSION {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported backup journal state codec {version}"),
        ));
    }
    let state: JournalState = serde_json::from_slice(&value[6..]).map_err(|error| {
        Error::new("E_STORAGE", format!("decode backup journal state: {error}"))
    })?;
    if encode_journal_state(&state)? != value {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal state is not canonical",
        ));
    }
    Ok(state)
}

fn validate_journal_state(state: &JournalState, meta: Option<&DurableMeta>) -> Result<()> {
    use crate::backup::incremental::{HARD_JOURNAL_MAX_BYTES, HARD_JOURNAL_MAX_COMMITS};

    if state.version != JOURNAL_CODEC_VERSION
        || state.chain_id.is_empty()
        || state.chain_id.len() > JOURNAL_CHAIN_ID_MAX_BYTES
        || state.chain_id.chars().any(char::is_control)
        || !is_canonical_sha256(&state.exported_checksum)
        || !is_canonical_sha256(&state.head_checksum)
        || state.baseline_sequence > state.exported_sequence
        || state.max_commits == 0
        || state.max_commits > HARD_JOURNAL_MAX_COMMITS
        || state.max_bytes == 0
        || state.max_bytes > HARD_JOURNAL_MAX_BYTES
        || state.commit_count > state.max_commits
        || state.expanded_bytes > state.max_bytes
    {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal state violates its version, identity, or capacity contract",
        ));
    }
    match (state.first_retained_sequence, state.last_retained_sequence) {
        (None, None) if state.commit_count == 0 && state.expanded_bytes == 0 => {
            if state.head_checksum != state.exported_checksum {
                return Err(Error::new(
                    "E_STORAGE",
                    "empty backup journal head does not match exported head",
                ));
            }
        }
        (Some(first), Some(last)) => {
            let count = last
                .checked_sub(first)
                .and_then(|distance| distance.checked_add(1))
                .ok_or_else(|| Error::new("E_STORAGE", "backup journal range is invalid"))?;
            if first != state.exported_sequence.saturating_add(1)
                || last < first
                || count != state.commit_count
                || state.expanded_bytes == 0
            {
                return Err(Error::new(
                    "E_STORAGE",
                    "backup journal retained range is inconsistent",
                ));
            }
        }
        _ => {
            return Err(Error::new(
                "E_STORAGE",
                "backup journal retained range is incomplete",
            ));
        }
    }
    if let Some(meta) = meta
        && state
            .last_retained_sequence
            .unwrap_or(state.exported_sequence)
            != meta.sequence
    {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal head does not match the database commit sequence",
        ));
    }
    Ok(())
}

fn read_journal_state_and_validate(
    transaction: &redb::ReadTransaction,
    meta: &DurableMeta,
    layout: StorageLayout,
) -> Result<Option<JournalState>> {
    if !layout.supports_journal() {
        return Ok(None);
    }
    let state_table = transaction
        .open_table(BACKUP_CHAIN_STATE)
        .map_err(|error| storage_error("open backup chain state table", error))?;
    if state_table
        .len()
        .map_err(|error| storage_error("count backup chain state", error))?
        > 1
    {
        return Err(Error::new(
            "E_STORAGE",
            "backup chain state table contains multiple entries",
        ));
    }
    let state = state_table
        .get(JOURNAL_STATE_KEY)
        .map_err(|error| storage_error("read backup chain state", error))?
        .map(|value| decode_journal_state(value.value()))
        .transpose()?;
    let journal = transaction
        .open_table(BACKUP_JOURNAL)
        .map_err(|error| storage_error("open backup journal table", error))?;
    let Some(state) = state else {
        if !journal
            .is_empty()
            .map_err(|error| storage_error("inspect disabled backup journal", error))?
        {
            return Err(Error::new(
                "E_STORAGE",
                "disabled backup journal still contains records",
            ));
        }
        return Ok(None);
    };
    validate_journal_state(&state, Some(meta))?;
    validate_journal_records(&journal, &state, layout)?;
    Ok(Some(state))
}

fn validate_journal_records(
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    state: &JournalState,
    layout: StorageLayout,
) -> Result<()> {
    let mut storage_head = None;
    let mut expected_sequence = state.first_retained_sequence;
    let mut expected_ordinal = 0u64;
    let mut expected_parent = state.exported_checksum.clone();
    let mut digest: Option<Sha256> = None;
    let mut previous_kind = 0u8;
    let mut previous_change_key = Vec::new();
    let mut expected_counts = [0u64; 4];
    let mut actual_counts = [0u64; 4];
    let mut commits = 0u64;
    let mut bytes = 0u64;
    for entry in table
        .iter()
        .map_err(|error| storage_error("iterate backup journal", error))?
    {
        let (key, value) = entry.map_err(|error| storage_error("read backup journal", error))?;
        let journal_key = key.value();
        let value = value.value();
        bytes = bytes
            .checked_add(usize_u64(journal_key.len()))
            .and_then(|total| total.checked_add(usize_u64(value.len())))
            .ok_or_else(|| Error::new("E_STORAGE", "backup journal byte count overflow"))?;
        let (sequence, ordinal) = decode_journal_key(journal_key)?;
        if Some(sequence) != expected_sequence || ordinal != expected_ordinal {
            return Err(Error::new(
                "E_STORAGE",
                "backup journal sequence or ordinal is not contiguous",
            ));
        }
        let (kind, payload) = decode_journal_record(value)?;
        if ordinal == 0 {
            if kind != 16 {
                return Err(Error::new(
                    "E_STORAGE",
                    "backup journal commit has no begin record",
                ));
            }
            let (stored_sequence, parent, counts, commit_layout) = decode_journal_begin(payload)?;
            if layout.has_header() != commit_layout.is_some() {
                return Err(Error::new(
                    "E_STORAGE",
                    "journal commit storage header does not match its record codec",
                ));
            }
            if let Some(commit_layout) = commit_layout {
                if storage_head.is_some_and(|previous| previous != commit_layout) {
                    return Err(Error::new(
                        "E_STORAGE",
                        "journal commit storage header is not contiguous",
                    ));
                }
                storage_head = Some(commit_layout);
            }
            if stored_sequence != sequence || parent != expected_parent {
                return Err(Error::new(
                    "E_STORAGE",
                    "backup journal commit parent or sequence is inconsistent",
                ));
            }
            let mut current = Sha256::new();
            current.update(JOURNAL_COMMIT_DOMAIN);
            current.update(parent.as_bytes());
            current.update(journal_key);
            current.update(value);
            digest = Some(current);
            previous_kind = kind;
            previous_change_key.clear();
            expected_counts = counts;
            actual_counts = [0; 4];
        } else if kind == 26 {
            if !layout.has_header() || digest.is_none() || ordinal != 1 {
                return Err(Error::new(
                    "E_STORAGE",
                    "storage header transition is misplaced",
                ));
            }
            let (before, after) = decode_header_transition(payload)?;
            if storage_head.is_some_and(|previous| previous != before) {
                return Err(Error::new(
                    "E_STORAGE",
                    "storage header transition does not extend its previous header",
                ));
            }
            storage_head = Some(after);
            let hash = digest
                .as_mut()
                .expect("transition checked the active digest");
            hash.update(journal_key);
            hash.update(value);
        } else if kind == 25 {
            if !is_canonical_sha256(std::str::from_utf8(payload).unwrap_or("")) {
                return Err(Error::new(
                    "E_STORAGE",
                    "backup journal end checksum is invalid",
                ));
            }
            let actual = format!(
                "sha256:{:x}",
                digest
                    .take()
                    .ok_or_else(|| Error::new("E_STORAGE", "backup journal end is misplaced"))?
                    .finalize()
            );
            let stored = std::str::from_utf8(payload)
                .map_err(|_| Error::new("E_STORAGE", "backup journal checksum is not UTF-8"))?;
            if stored != actual {
                return Err(Error::new(
                    "E_STORAGE",
                    "backup journal commit checksum mismatch",
                ));
            }
            if actual_counts != expected_counts {
                return Err(Error::new(
                    "E_STORAGE",
                    "backup journal commit change counts are inconsistent",
                ));
            }
            expected_parent = actual;
            expected_sequence = sequence.checked_add(1);
            expected_ordinal = 0;
            previous_kind = 0;
            previous_change_key.clear();
            commits = commits
                .checked_add(1)
                .ok_or_else(|| Error::new("E_STORAGE", "backup journal commit count overflow"))?;
            continue;
        } else {
            if digest.is_none() || !(17..=24).contains(&kind) || kind < previous_kind {
                return Err(Error::new(
                    "E_STORAGE",
                    "backup journal records are out of canonical order",
                ));
            }
            let change_key = validate_journal_change_payload(kind, payload)?;
            if kind == previous_kind && change_key <= previous_change_key.as_slice() {
                return Err(Error::new(
                    "E_STORAGE",
                    "backup journal change keys are duplicated or unordered",
                ));
            }
            let current = digest.as_mut().expect("commit digest was checked");
            current.update(journal_key);
            current.update(value);
            previous_change_key.clear();
            previous_change_key.extend_from_slice(change_key);
            previous_kind = kind;
            let count_index = usize::from((kind - 17) / 2);
            actual_counts[count_index] = actual_counts[count_index]
                .checked_add(1)
                .ok_or_else(|| Error::new("E_STORAGE", "backup journal change count overflow"))?;
        }
        expected_ordinal = expected_ordinal
            .checked_add(1)
            .ok_or_else(|| Error::new("E_STORAGE", "backup journal ordinal overflow"))?;
    }
    if storage_head.is_some_and(|head| head != layout) {
        return Err(Error::new(
            "E_STORAGE",
            "retained journal header contradicts durable storage_header",
        ));
    }
    if digest.is_some()
        || commits != state.commit_count
        || bytes != state.expanded_bytes
        || expected_parent != state.head_checksum
    {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal records do not match their durable state",
        ));
    }
    Ok(())
}

fn decode_journal_begin(payload: &[u8]) -> Result<(u64, String, [u64; 4], Option<StorageLayout>)> {
    if payload.len() < 8 {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal begin record is truncated",
        ));
    }
    let sequence = u64::from_be_bytes(payload[..8].try_into().expect("fixed slice"));
    let (parent, mut remaining) = take_journal_bytes(&payload[8..])?;
    let parent = std::str::from_utf8(parent)
        .map_err(|_| Error::new("E_STORAGE", "backup journal parent is not UTF-8"))?
        .to_owned();
    if !is_canonical_sha256(&parent) || remaining.len() < 16 {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal begin metadata is invalid",
        ));
    }
    remaining = &remaining[16..];
    let (schema_hash, tail) = take_journal_bytes(remaining)?;
    if tail.len() < 32 {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal begin counts are invalid",
        ));
    }
    let schema_hash = std::str::from_utf8(schema_hash)
        .map_err(|_| Error::new("E_STORAGE", "backup journal schema hash is not UTF-8"))?;
    if !is_canonical_sha256(schema_hash) {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal schema hash is invalid",
        ));
    }
    let mut counts = [0u64; 4];
    for (index, count) in counts.iter_mut().enumerate() {
        let start = index * 8;
        *count = u64::from_be_bytes(tail[start..start + 8].try_into().expect("fixed slice"));
    }
    let storage_layout = if tail.len() == 32 {
        None
    } else {
        let (header, trailing) = take_journal_bytes(&tail[32..])?;
        if !trailing.is_empty() {
            return Err(Error::new(
                "E_STORAGE",
                "journal commit storage header has trailing bytes",
            ));
        }
        let layout = StorageHeader::decode_any(header)?.layout()?;
        if layout.journal != JOURNAL_CODEC_VERSION {
            return Err(Error::new(
                "E_STORAGE",
                "journal commit requires an installed journal codec",
            ));
        }
        Some(layout)
    };
    Ok((sequence, parent, counts, storage_layout))
}

pub(crate) fn journal_begin_storage_layout(payload: &[u8]) -> Result<Option<StorageLayout>> {
    decode_journal_begin(payload).map(|(_, _, _, layout)| layout)
}

fn validate_journal_change_payload(kind: u8, payload: &[u8]) -> Result<&[u8]> {
    let (key, remaining) = take_journal_bytes(payload)?;
    let trailing = if matches!(kind, 18 | 20 | 22 | 24) {
        let (_, trailing) = take_journal_bytes(remaining)?;
        trailing
    } else {
        remaining
    };
    if !trailing.is_empty() {
        return Err(Error::new(
            "E_STORAGE",
            "backup journal change record has trailing bytes",
        ));
    }
    Ok(key)
}

pub(crate) fn encode_header_transition(
    before: StorageLayout,
    after: StorageLayout,
) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    push_journal_bytes(&mut payload, &StorageHeader::encode_layout(before)?)?;
    push_journal_bytes(&mut payload, &StorageHeader::encode_layout(after)?)?;
    decode_header_transition(&payload)?;
    Ok(payload)
}

pub(crate) fn decode_header_transition(payload: &[u8]) -> Result<(StorageLayout, StorageLayout)> {
    let (before, tail) = take_journal_bytes(payload)?;
    let (after, tail) = take_journal_bytes(tail)?;
    if !tail.is_empty() {
        return Err(Error::new(
            "E_STORAGE",
            "storage header transition has trailing bytes",
        ));
    }
    let before = StorageHeader::decode_any(before)?.layout()?;
    let after = StorageHeader::decode_any(after)?.layout()?;
    if !after.has_header()
        || before == after
        || before.capabilities & !after.capabilities != 0
        || before.journal > after.journal
    {
        return Err(Error::new(
            "E_STORAGE",
            "storage header transition removes required semantics",
        ));
    }
    Ok((before, after))
}

fn take_journal_bytes(bytes: &[u8]) -> Result<(&[u8], &[u8])> {
    if bytes.len() < 4 {
        return Err(Error::new("E_STORAGE", "backup journal field is truncated"));
    }
    let len = u32::from_be_bytes(bytes[..4].try_into().expect("fixed slice")) as usize;
    let end = 4usize
        .checked_add(len)
        .ok_or_else(|| Error::new("E_STORAGE", "backup journal field length overflow"))?;
    if end > bytes.len() {
        return Err(Error::new("E_STORAGE", "backup journal field is truncated"));
    }
    Ok((&bytes[4..end], &bytes[end..]))
}

fn is_canonical_sha256(value: &str) -> bool {
    value.len() == 71
        && value.starts_with("sha256:")
        && value[7..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn encode_receipt(receipt: &IdempotencyReceipt, version: u16) -> Result<Vec<u8>> {
    let mut value = Vec::from(RECEIPT_MAGIC.as_slice());
    value.extend_from_slice(&version.to_be_bytes());
    value.extend(encoded_receipt(receipt)?);
    Ok(value)
}

pub(crate) fn decode_receipt(value: &[u8], expected_version: u16) -> Result<IdempotencyReceipt> {
    if value.len() < 6 || &value[..4] != RECEIPT_MAGIC {
        return Err(Error::new(
            "E_STORAGE",
            "invalid idempotency receipt codec magic",
        ));
    }
    let version = u16::from_be_bytes(value[4..6].try_into().unwrap());
    if version != expected_version {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported idempotency receipt codec version {version}"),
        ));
    }
    serde_json::from_slice(&value[6..])
        .map_err(|error| Error::new("E_STORAGE", format!("decode idempotency receipt: {error}")))
}

fn read_fixed<const N: usize>(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> Result<[u8; N]> {
    read_bytes(table, key)?.try_into().map_err(|_| {
        Error::new(
            "E_STORAGE",
            format!("invalid byte length for meta key '{key}'"),
        )
    })
}

fn read_bytes(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> Result<Vec<u8>> {
    table
        .get(key)
        .map_err(|error| storage_error("read meta entry", error))?
        .map(|value| value.value().to_vec())
        .ok_or_else(|| Error::new("E_STORAGE", format!("missing meta key '{key}'")))
}

fn generation_bounds(generation: u64) -> Result<OwnedKeyBounds> {
    let prefix = generation_prefix(generation)?;
    let upper = prefix_successor_bytes(&prefix)
        .map(Bound::Excluded)
        .ok_or_else(|| Error::new("E_STORAGE", "generation key prefix has no successor"))?;
    Ok((Bound::Included(prefix), upper))
}

fn generation_scan_bounds(generation: GenerationRef) -> Result<OwnedKeyBounds> {
    match generation {
        GenerationRef::Legacy0 => Ok((Bound::Unbounded, Bound::Unbounded)),
        GenerationRef::Generated(id) => generation_bounds(id),
    }
}

fn physical_generation_bound(
    generation: GenerationRef,
    bound: Bound<Vec<u8>>,
) -> Result<Bound<Vec<u8>>> {
    match bound {
        Bound::Included(key) => Ok(Bound::Included(physical_generation_key(generation, &key)?)),
        Bound::Excluded(key) => Ok(Bound::Excluded(physical_generation_key(generation, &key)?)),
        Bound::Unbounded => Ok(Bound::Unbounded),
    }
}

fn physical_generation_key(generation: GenerationRef, logical: &[u8]) -> Result<Vec<u8>> {
    match generation {
        GenerationRef::Legacy0 => Ok(logical.to_vec()),
        GenerationRef::Generated(id) => encode_generation_key(id, logical),
    }
}

fn logical_generation_key(generation: GenerationRef, physical: &[u8]) -> Result<&[u8]> {
    match generation {
        GenerationRef::Legacy0 => Ok(physical),
        GenerationRef::Generated(id) => decode_generation_key(physical, id),
    }
}

fn read_catalog_table(
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    layout: StorageLayout,
    generation: Option<u64>,
) -> Result<(Vec<DurableCatalogEntry>, bool)> {
    let mut entries = Vec::new();
    let mut canonical = true;
    if let Some(generation) = generation {
        let (lower, upper) = generation_bounds(generation)?;
        let bounds = (borrowed_bound(&lower), borrowed_bound(&upper));
        for entry in table
            .range::<&[u8]>(bounds)
            .map_err(|error| storage_error("iterate generation catalog table", error))?
        {
            let (key, value) =
                entry.map_err(|error| storage_error("read generation catalog entry", error))?;
            let key = decode_generation_key(key.value(), generation)?;
            let value = value.value();
            entries.push(decode_catalog_entry(key, value, layout.catalog)?);
            canonical &= catalog_value_is_canonical(value, layout.catalog);
        }
    } else {
        for entry in table
            .iter()
            .map_err(|error| storage_error("iterate catalog table", error))?
        {
            let (key, value) = entry.map_err(|error| storage_error("read catalog entry", error))?;
            let value = value.value();
            entries.push(decode_catalog_entry(key.value(), value, layout.catalog)?);
            canonical &= catalog_value_is_canonical(value, layout.catalog);
        }
    }
    Ok((entries, canonical))
}

fn read_complete_catalog_table(
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    layout: StorageLayout,
    generation: Option<u64>,
) -> Result<StoredCatalog> {
    let mut entries = Vec::new();
    let mut stored = BTreeMap::new();
    if let Some(generation) = generation {
        let (lower, upper) = generation_bounds(generation)?;
        let bounds = (borrowed_bound(&lower), borrowed_bound(&upper));
        for entry in table
            .range::<&[u8]>(bounds)
            .map_err(|error| storage_error("iterate generation catalog table", error))?
        {
            let (key, value) =
                entry.map_err(|error| storage_error("read generation catalog entry", error))?;
            let key = decode_generation_key(key.value(), generation)?.to_vec();
            let value = value.value().to_vec();
            entries.push(decode_catalog_entry(&key, &value, layout.catalog)?);
            stored.insert(key, value);
        }
    } else {
        for entry in table
            .iter()
            .map_err(|error| storage_error("iterate catalog table", error))?
        {
            let (key, value) = entry.map_err(|error| storage_error("read catalog entry", error))?;
            let key = key.value().to_vec();
            let value = value.value().to_vec();
            entries.push(decode_catalog_entry(&key, &value, layout.catalog)?);
            stored.insert(key, value);
        }
    }
    Ok((entries, stored))
}

type StoredRows = (Vec<(u64, RowId, Vec<u8>)>, BTreeMap<Vec<u8>, Vec<u8>>);

fn read_complete_rows_table(
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    generation: Option<u64>,
) -> Result<StoredRows> {
    let mut rows = Vec::new();
    let mut stored = BTreeMap::new();
    if let Some(generation) = generation {
        let (lower, upper) = generation_bounds(generation)?;
        let bounds = (borrowed_bound(&lower), borrowed_bound(&upper));
        for entry in table
            .range::<&[u8]>(bounds)
            .map_err(|error| storage_error("iterate generation rows table", error))?
        {
            let (key, value) =
                entry.map_err(|error| storage_error("read generation row", error))?;
            let key = decode_generation_key(key.value(), generation)?.to_vec();
            let value = value.value().to_vec();
            let (table_id, row_id) = decode_row_key(&key)?;
            rows.push((table_id, row_id, value.clone()));
            stored.insert(key, value);
        }
    } else {
        for entry in table
            .iter()
            .map_err(|error| storage_error("iterate rows table", error))?
        {
            let (key, value) = entry.map_err(|error| storage_error("read row", error))?;
            let key = key.value().to_vec();
            let value = value.value().to_vec();
            let (table_id, row_id) = decode_row_key(&key)?;
            rows.push((table_id, row_id, value.clone()));
            stored.insert(key, value);
        }
    }
    Ok((rows, stored))
}

fn read_complete_index_table(
    table: &impl ReadableTable<&'static [u8], u8>,
    layout: StorageLayout,
    generation: Option<u64>,
) -> Result<BTreeSet<Vec<u8>>> {
    let mut keys = BTreeSet::new();
    if let Some(generation) = generation {
        let (lower, upper) = generation_bounds(generation)?;
        let bounds = (borrowed_bound(&lower), borrowed_bound(&upper));
        for entry in table
            .range::<&[u8]>(bounds)
            .map_err(|error| storage_error("iterate generation index table", error))?
        {
            let (key, _) =
                entry.map_err(|error| storage_error("read generation index entry", error))?;
            let key = decode_generation_key(key.value(), generation)?.to_vec();
            validate_index_key(&key, layout.index)?;
            keys.insert(key);
        }
    } else {
        for entry in table
            .iter()
            .map_err(|error| storage_error("iterate secondary index table", error))?
        {
            let (key, _) =
                entry.map_err(|error| storage_error("read secondary index entry", error))?;
            validate_index_key(key.value(), layout.index)?;
            keys.insert(key.value().to_vec());
        }
    }
    Ok(keys)
}

fn catalog_value_is_canonical(value: &[u8], version: u16) -> bool {
    value
        .get(4..6)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u16::from_be_bytes)
        == Some(version)
}

fn encode_maintenance_manifest(manifest: &MaintenanceManifest) -> Result<Vec<u8>> {
    let mut value = Vec::from(MAINTENANCE_MAGIC.as_slice());
    value.extend_from_slice(&MAINTENANCE_CODEC_VERSION.to_be_bytes());
    value.extend(serde_json::to_vec(manifest).map_err(|error| {
        Error::new(
            "E_STORAGE",
            format!("encode maintenance generation manifest: {error}"),
        )
    })?);
    Ok(value)
}

fn decode_maintenance_manifest(value: &[u8]) -> Result<MaintenanceManifest> {
    if value.len() < 6 || &value[..4] != MAINTENANCE_MAGIC {
        return Err(Error::new(
            "E_STORAGE",
            "invalid maintenance generation manifest codec magic",
        ));
    }
    let version = u16::from_be_bytes(value[4..6].try_into().unwrap());
    if version != MAINTENANCE_CODEC_VERSION {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported maintenance generation manifest codec version {version}"),
        ));
    }
    serde_json::from_slice(&value[6..]).map_err(|error| {
        Error::new(
            "E_STORAGE",
            format!("decode maintenance generation manifest: {error}"),
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GenerationSummary {
    catalog_digest: String,
    rows: u64,
    indexes: u64,
    logical_bytes: u64,
    rolling_digest: String,
}

fn read_maintenance_manifest(
    transaction: &redb::ReadTransaction,
) -> Result<Option<(u64, MaintenanceManifest)>> {
    let table = transaction
        .open_table(MAINTENANCE_GENERATION)
        .map_err(|error| storage_error("open maintenance generation table", error))?;
    let mut found = None;
    for entry in table
        .iter()
        .map_err(|error| storage_error("iterate maintenance generation table", error))?
    {
        let (id, value) =
            entry.map_err(|error| storage_error("read maintenance generation", error))?;
        if found.is_some() {
            return Err(Error::new(
                "E_STORAGE",
                "multiple maintenance generation manifests are not supported",
            ));
        }
        found = Some((id.value(), decode_maintenance_manifest(value.value())?));
    }
    Ok(found)
}

fn verify_manifest_file(manifest: &MaintenanceManifest, file: &MigrationFile) -> Result<()> {
    if manifest.migration_id != file.id
        || manifest.migration_parent != file.parent
        || manifest.migration_checksum != file.checksum
        || manifest.executor_version != MAINTENANCE_EXECUTOR_VERSION
    {
        return Err(Error::new(
            "E_MAINTENANCE_CONFLICT",
            "migration file or executor does not match the durable maintenance checkpoint",
        ));
    }
    Ok(())
}

fn verify_maintenance_file(info: &MaintenanceInfo, file: &MigrationFile) -> Result<()> {
    if info.migration_id != file.id || info.migration_checksum != file.checksum {
        return Err(Error::new(
            "E_MAINTENANCE_CONFLICT",
            "migration file does not match the durable maintenance checkpoint",
        ));
    }
    Ok(())
}

fn maintenance_time_ms() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::new("E_TIME", error.to_string()))?
        .as_millis()
        .try_into()
        .map_err(|_| Error::new("E_LIMIT", "maintenance timestamp exceeds u64"))
}

fn digest_bytes_map(values: &BTreeMap<Vec<u8>, Vec<u8>>) -> String {
    let mut digest = Sha256::new();
    for (key, value) in values {
        digest.update(u64::try_from(key.len()).unwrap_or(u64::MAX).to_be_bytes());
        digest.update(key);
        digest.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
        digest.update(value);
    }
    format!("sha256:{:x}", digest.finalize())
}

fn empty_rolling_digest() -> String {
    format!("sha256:{:x}", Sha256::digest([]))
}

fn advance_rolling_digest(current: &str, rows: &BTreeMap<Vec<u8>, Vec<u8>>) -> Result<String> {
    let mut rolling = current.to_owned();
    for (key, value) in rows {
        rolling = advance_rolling_digest_entry(&rolling, key, value)?;
    }
    Ok(rolling)
}

fn advance_rolling_digest_entry(current: &str, key: &[u8], value: &[u8]) -> Result<String> {
    if !current.starts_with("sha256:") {
        return Err(Error::new(
            "E_STORAGE",
            "maintenance rolling digest is not canonical",
        ));
    }
    let mut digest = Sha256::new();
    digest.update(current.as_bytes());
    digest.update(u64::try_from(key.len()).unwrap_or(u64::MAX).to_be_bytes());
    digest.update(key);
    digest.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
    digest.update(value);
    Ok(format!("sha256:{:x}", digest.finalize()))
}

fn delete_bytes_entries(
    table: &mut redb::Table<'_, &[u8], &[u8]>,
    generation: GenerationRef,
    limit: usize,
) -> Result<usize> {
    if limit == 0 {
        return Ok(0);
    }
    let (lower, upper) = generation_scan_bounds(generation)?;
    let keys = table
        .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
        .map_err(|error| storage_error("scan generation entries for reclaim", error))?
        .take(limit)
        .map(|entry| {
            entry
                .map(|(key, _)| key.value().to_vec())
                .map_err(|error| storage_error("read generation entry for reclaim", error))
        })
        .collect::<Result<Vec<_>>>()?;
    for key in &keys {
        table
            .remove(key.as_slice())
            .map_err(|error| storage_error("delete generation entry", error))?;
    }
    Ok(keys.len())
}

fn delete_set_entries(
    table: &mut redb::Table<'_, &[u8], u8>,
    generation: GenerationRef,
    limit: usize,
) -> Result<usize> {
    if limit == 0 {
        return Ok(0);
    }
    let (lower, upper) = generation_scan_bounds(generation)?;
    let keys = table
        .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
        .map_err(|error| storage_error("scan generation indexes for reclaim", error))?
        .take(limit)
        .map(|entry| {
            entry
                .map(|(key, _)| key.value().to_vec())
                .map_err(|error| storage_error("read generation index for reclaim", error))
        })
        .collect::<Result<Vec<_>>>()?;
    for key in &keys {
        table
            .remove(key.as_slice())
            .map_err(|error| storage_error("delete generation index", error))?;
    }
    Ok(keys.len())
}

fn generation_tables_empty(
    transaction: &redb::WriteTransaction,
    generation: GenerationRef,
) -> Result<bool> {
    let (lower, upper) = generation_scan_bounds(generation)?;
    let catalog_empty = match generation {
        GenerationRef::Legacy0 => transaction
            .open_table(CATALOG)
            .map_err(|error| storage_error("open reclaim catalog", error))?
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("check reclaim catalog", error))?
            .next()
            .is_none(),
        GenerationRef::Generated(_) => transaction
            .open_table(GENERATION_CATALOG)
            .map_err(|error| storage_error("open reclaim catalog", error))?
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("check reclaim catalog", error))?
            .next()
            .is_none(),
    };
    let rows_empty = match generation {
        GenerationRef::Legacy0 => transaction
            .open_table(ROWS)
            .map_err(|error| storage_error("open reclaim rows", error))?
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("check reclaim rows", error))?
            .next()
            .is_none(),
        GenerationRef::Generated(_) => transaction
            .open_table(GENERATION_ROWS)
            .map_err(|error| storage_error("open reclaim rows", error))?
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("check reclaim rows", error))?
            .next()
            .is_none(),
    };
    let indexes_empty = match generation {
        GenerationRef::Legacy0 => transaction
            .open_table(SECONDARY_INDEX)
            .map_err(|error| storage_error("open reclaim indexes", error))?
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("check reclaim indexes", error))?
            .next()
            .is_none(),
        GenerationRef::Generated(_) => transaction
            .open_table(GENERATION_INDEX)
            .map_err(|error| storage_error("open reclaim indexes", error))?
            .range::<&[u8]>((borrowed_bound(&lower), borrowed_bound(&upper)))
            .map_err(|error| storage_error("check reclaim indexes", error))?
            .next()
            .is_none(),
    };
    Ok(catalog_empty && rows_empty && indexes_empty)
}

fn validate_generation_state(
    transaction: &redb::ReadTransaction,
    meta: &DurableMeta,
    layout: StorageLayout,
    generation: GenerationState,
) -> Result<()> {
    if layout.format < PRODUCTION_STORAGE_FORMAT_VERSION {
        if generation != GenerationState::legacy() {
            return Err(Error::new(
                "E_STORAGE",
                "pre-generation storage has generation metadata",
            ));
        }
        return Ok(());
    }
    if generation.next_id == 0
        || matches!(generation.active, GenerationRef::Generated(id) if id >= generation.next_id)
    {
        return Err(Error::new(
            "E_STORAGE",
            "active generation is not below the next monotonic generation ID",
        ));
    }
    transaction
        .open_table(GENERATION_CATALOG)
        .map_err(|error| storage_error("open generation catalog table", error))?;
    transaction
        .open_table(GENERATION_ROWS)
        .map_err(|error| storage_error("open generation rows table", error))?;
    transaction
        .open_table(GENERATION_INDEX)
        .map_err(|error| storage_error("open generation index table", error))?;
    let manifests = transaction
        .open_table(MAINTENANCE_GENERATION)
        .map_err(|error| storage_error("open maintenance generation table", error))?;
    let mut unfinished = 0_usize;
    let mut instance_mismatch = false;
    for entry in manifests
        .iter()
        .map_err(|error| storage_error("iterate maintenance generation table", error))?
    {
        let (id, value) =
            entry.map_err(|error| storage_error("read maintenance generation", error))?;
        let id = id.value();
        let manifest = decode_maintenance_manifest(value.value())?;
        if id == 0 || manifest.target != GenerationRef::Generated(id) || id >= generation.next_id {
            return Err(Error::new(
                "E_STORAGE",
                "maintenance manifest contradicts its generation ID allocation",
            ));
        }
        if let GenerationRef::Generated(source) = manifest.source
            && source >= generation.next_id
        {
            return Err(Error::new(
                "E_STORAGE",
                "maintenance manifest source generation was never allocated",
            ));
        }
        instance_mismatch |= manifest.database_instance != meta.cursor_instance_id;
        match manifest.state {
            MaintenanceState::Building | MaintenanceState::Ready | MaintenanceState::Aborting => {
                unfinished = unfinished.saturating_add(1);
                if manifest.source != generation.active || manifest.target == generation.active {
                    return Err(Error::new(
                        "E_STORAGE",
                        "unfinished maintenance manifest contradicts the active generation",
                    ));
                }
            }
            MaintenanceState::Reclaimable => {
                if manifest.target != generation.active || manifest.source == generation.active {
                    return Err(Error::new(
                        "E_STORAGE",
                        "reclaimable maintenance manifest contradicts the active generation",
                    ));
                }
            }
        }
    }
    if unfinished > 1 {
        return Err(Error::new(
            "E_STORAGE",
            "multiple unfinished maintenance generations are not supported",
        ));
    }
    if instance_mismatch {
        return Err(Error::new(
            "E_STORAGE",
            "maintenance manifest belongs to a different database instance",
        ));
    }
    Ok(())
}

fn encode_catalog_key(kind: u8, stable_id: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    key.push(kind);
    key.extend_from_slice(&stable_id.to_be_bytes());
    key
}

fn encode_migration_entry(entry: &MigrationEntry) -> Result<Vec<u8>> {
    let mut value = Vec::from(MIGRATION_MAGIC.as_slice());
    value.extend_from_slice(&MIGRATION_CODEC_VERSION.to_be_bytes());
    value
        .extend(serde_json::to_vec(entry).map_err(|error| {
            Error::new("E_STORAGE", format!("encode migration entry: {error}"))
        })?);
    Ok(value)
}

pub(crate) fn decode_migration_entry(value: &[u8]) -> Result<MigrationEntry> {
    if value.len() < 6 || &value[..4] != MIGRATION_MAGIC {
        return Err(Error::new(
            "E_STORAGE",
            "invalid migration ledger codec magic",
        ));
    }
    let version = u16::from_be_bytes(value[4..6].try_into().unwrap());
    if version != MIGRATION_CODEC_VERSION {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported migration ledger codec version {version}"),
        ));
    }
    serde_json::from_slice(&value[6..]).map_err(|error| {
        Error::new(
            "E_STORAGE",
            format!("decode migration ledger entry: {error}"),
        )
    })
}

fn encode_catalog_entry(entry: &DurableCatalogEntry, version: u16) -> Result<Vec<u8>> {
    if !matches!(
        version,
        LEGACY_CATALOG_CODEC_VERSION
            | CATALOG_CODEC_VERSION
            | SCALAR_CATALOG_CODEC_VERSION
            | PRODUCTION_CATALOG_CODEC_VERSION
            | MAP_CATALOG_CODEC_VERSION
            | PARTIAL_CATALOG_CODEC_VERSION
            | REFERENCE_CATALOG_CODEC_VERSION
            | GENERATED_DEFAULT_CATALOG_CODEC_VERSION
    ) {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported catalog codec version {version}"),
        ));
    }
    if version < GENERATED_DEFAULT_CATALOG_CODEC_VERSION
        && (matches!(entry, DurableCatalogEntry::Sequence(_))
            || matches!(&entry, DurableCatalogEntry::Table(table) if !table.generated_defaults.is_empty()))
    {
        return Err(Error::new(
            "E_STORAGE",
            "generated defaults require catalog codec 8",
        ));
    }
    if matches!(entry, DurableCatalogEntry::Reference(_))
        && version < REFERENCE_CATALOG_CODEC_VERSION
    {
        return Err(Error::new(
            "E_STORAGE_UPGRADE_REQUIRED",
            "typed references require catalog codec 7",
        ));
    }
    let mut value = Vec::from(CATALOG_MAGIC.as_slice());
    value.extend_from_slice(&version.to_be_bytes());
    let mut json = serde_json::to_value(entry)
        .map_err(|error| Error::new("E_STORAGE", format!("encode catalog entry: {error}")))?;
    if let DurableCatalogEntry::Index { definition, .. } = entry {
        if definition.predicate.is_some() && version < PARTIAL_CATALOG_CODEC_VERSION {
            return Err(Error::new(
                "E_STORAGE_UPGRADE_REQUIRED",
                "partial unique indexes require storage format 10; run storage upgrade --to 10",
            ));
        }
        let components = definition.effective_components();
        if version < PRODUCTION_CATALOG_CODEC_VERSION
            && (components.len() != 1 || components[0].descending)
        {
            return Err(Error::new(
                "E_STORAGE_UPGRADE_REQUIRED",
                "composite or descending indexes require storage format 5; run storage upgrade --to 5",
            ));
        }
        let object = json
            .get_mut("value")
            .and_then(|value| value.get_mut("definition"))
            .and_then(serde_json::Value::as_object_mut)
            .expect("index catalog JSON has a definition object");
        if version < PRODUCTION_CATALOG_CODEC_VERSION {
            object.remove("components");
            object.insert(
                "column".into(),
                serde_json::Value::String(components[0].column.clone()),
            );
            object.insert(
                "field_path".into(),
                serde_json::to_value(&components[0].field_path).map_err(|error| {
                    Error::new("E_STORAGE", format!("encode index field path: {error}"))
                })?,
            );
        } else {
            object.remove("column");
            object.remove("field_path");
            object.insert(
                "components".into(),
                serde_json::to_value(components).map_err(|error| {
                    Error::new("E_STORAGE", format!("encode index components: {error}"))
                })?,
            );
        }
    }
    if version >= CATALOG_CODEC_VERSION
        && let DurableCatalogEntry::Index { definition, .. } = entry
    {
        let kind = if definition.kind.is_unique() {
            "unique"
        } else {
            "ordinary"
        };
        json.get_mut("value")
            .and_then(|value| value.get_mut("definition"))
            .and_then(serde_json::Value::as_object_mut)
            .expect("index catalog JSON has a definition object")
            .insert("kind".into(), serde_json::Value::String(kind.into()));
    }
    value.extend(
        serde_json::to_vec(&json)
            .map_err(|error| Error::new("E_STORAGE", format!("encode catalog entry: {error}")))?,
    );
    Ok(value)
}

pub(crate) fn decode_catalog_entry(
    key: &[u8],
    value: &[u8],
    expected_version: u16,
) -> Result<DurableCatalogEntry> {
    if key.len() != 9 {
        return Err(Error::new("E_STORAGE", "invalid durable catalog key"));
    }
    if value.len() < 6 || &value[..4] != CATALOG_MAGIC {
        return Err(Error::new("E_STORAGE", "invalid catalog codec magic"));
    }
    let version = u16::from_be_bytes(value[4..6].try_into().unwrap());
    let supported_legacy_entry = expected_version <= CATALOG_CODEC_VERSION
        && matches!(
            version,
            LEGACY_CATALOG_CODEC_VERSION | CATALOG_CODEC_VERSION
        );
    if !(LEGACY_CATALOG_CODEC_VERSION..=GENERATED_DEFAULT_CATALOG_CODEC_VERSION).contains(&version)
        || (!supported_legacy_entry && version != expected_version)
    {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported catalog codec version {version}"),
        ));
    }
    let entry: DurableCatalogEntry = serde_json::from_slice(&value[6..])
        .map_err(|error| Error::new("E_STORAGE", format!("decode catalog entry: {error}")))?;
    if version < GENERATED_DEFAULT_CATALOG_CODEC_VERSION
        && (matches!(entry, DurableCatalogEntry::Sequence(_))
            || matches!(&entry, DurableCatalogEntry::Table(table) if !table.generated_defaults.is_empty()))
    {
        return Err(Error::new(
            "E_STORAGE",
            "generated defaults require catalog codec 8",
        ));
    }
    if matches!(entry, DurableCatalogEntry::Reference(_))
        && version < REFERENCE_CATALOG_CODEC_VERSION
    {
        return Err(Error::new(
            "E_STORAGE",
            "reference entry requires catalog codec 7",
        ));
    }
    let id = u64::from_be_bytes(key[1..].try_into().unwrap());
    if key[0] != entry.kind_tag() || id != entry.stable_id() {
        return Err(Error::new(
            "E_STORAGE",
            "catalog key does not match its encoded definition",
        ));
    }
    Ok(entry)
}

fn encode_row_key(table_id: u64, row_id: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(16);
    key.extend_from_slice(&table_id.to_be_bytes());
    key.extend_from_slice(&row_id.to_be_bytes());
    key
}

fn encode_generation_key(generation: u64, inner: &[u8]) -> Result<Vec<u8>> {
    if generation == 0 {
        return Err(Error::new(
            "E_STORAGE",
            "generated key requires a nonzero generation ID",
        ));
    }
    let mut key = Vec::with_capacity(14_usize.saturating_add(inner.len()));
    key.extend_from_slice(GENERATION_KEY_MAGIC);
    key.extend_from_slice(&GENERATION_KEY_CODEC_VERSION.to_be_bytes());
    key.extend_from_slice(&generation.to_be_bytes());
    key.extend_from_slice(inner);
    Ok(key)
}

fn decode_generation_key(key: &[u8], expected_generation: u64) -> Result<&[u8]> {
    if key.len() < 14 || &key[..4] != GENERATION_KEY_MAGIC {
        return Err(Error::new(
            "E_STORAGE",
            "invalid generation key codec magic",
        ));
    }
    let version = u16::from_be_bytes(key[4..6].try_into().unwrap());
    if version != GENERATION_KEY_CODEC_VERSION {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported generation key codec version {version}"),
        ));
    }
    let generation = u64::from_be_bytes(key[6..14].try_into().unwrap());
    if generation == 0 || generation != expected_generation {
        return Err(Error::new(
            "E_STORAGE",
            "generation key does not match the active generation",
        ));
    }
    Ok(&key[14..])
}

fn generation_prefix(generation: u64) -> Result<Vec<u8>> {
    encode_generation_key(generation, &[])
}

pub(crate) fn decode_row_key(key: &[u8]) -> Result<(u64, u64)> {
    if key.len() != 16 {
        return Err(Error::new("E_STORAGE", "invalid durable row key"));
    }
    Ok((
        u64::from_be_bytes(key[..8].try_into().unwrap()),
        u64::from_be_bytes(key[8..].try_into().unwrap()),
    ))
}

fn encode_index_key(
    database: &Database,
    index_id: u64,
    value: &Value,
    row_id: u64,
    version: u16,
) -> Result<Vec<u8>> {
    if version == PRODUCTION_INDEX_KEY_VERSION {
        return database.encode_secondary_index_key_v3(index_id, value, row_id);
    }
    if version == MAP_INDEX_KEY_VERSION {
        return database.encode_secondary_index_key_v4(index_id, value, row_id);
    }
    let mut key = Vec::new();
    key.extend_from_slice(INDEX_MAGIC);
    key.extend_from_slice(&version.to_be_bytes());
    key.extend_from_slice(&index_id.to_be_bytes());
    match version {
        INDEX_KEY_VERSION => {
            let value = value.index_key();
            let value_len = u32::try_from(value.len())
                .map_err(|_| Error::new("E_LIMIT", "secondary index key exceeds u32 length"))?;
            key.extend_from_slice(&value_len.to_be_bytes());
            key.extend_from_slice(value.as_bytes());
        }
        SCALAR_INDEX_KEY_VERSION => encode_ordered_value(value, &mut key, 0)?,
        _ => {
            return Err(Error::new(
                "E_STORAGE",
                format!("unsupported secondary index key version {version}"),
            ));
        }
    }
    key.extend_from_slice(&row_id.to_be_bytes());
    Ok(key)
}

fn validate_index_key(key: &[u8], expected_version: u16) -> Result<()> {
    if key.len() < 23 || &key[..4] != INDEX_MAGIC {
        return Err(Error::new("E_STORAGE", "invalid secondary index key"));
    }
    let version = u16::from_be_bytes(key[4..6].try_into().unwrap());
    if version != expected_version {
        return Err(Error::new(
            "E_STORAGE",
            format!("unsupported secondary index key version {version}"),
        ));
    }
    if version == PRODUCTION_INDEX_KEY_VERSION {
        return crate::ordered_key::validate_complete(key);
    }
    if version == MAP_INDEX_KEY_VERSION {
        return crate::ordered_key::validate_complete_v4(key);
    }
    if version == INDEX_KEY_VERSION {
        if key.len() < 26 {
            return Err(Error::new(
                "E_STORAGE",
                "invalid secondary index key length",
            ));
        }
        let value_len = u32::from_be_bytes(key[14..18].try_into().unwrap()) as usize;
        if key.len() != 26usize.saturating_add(value_len) {
            return Err(Error::new(
                "E_STORAGE",
                "invalid secondary index key length",
            ));
        }
        std::str::from_utf8(&key[18..18 + value_len])
            .map_err(|error| Error::new("E_STORAGE", format!("index key is not UTF-8: {error}")))?;
    }
    Ok(())
}

fn encode_ordered_value(value: &Value, output: &mut Vec<u8>, depth: usize) -> Result<()> {
    if depth > crate::model::MAX_DEPTH {
        return Err(Error::new(
            "E_LIMIT",
            "secondary index value is too deeply nested",
        ));
    }
    match value {
        Value::Null => output.push(0x00),
        Value::Bool(false) => output.extend_from_slice(&[0x01, 0x00]),
        Value::Bool(true) => output.extend_from_slice(&[0x01, 0x01]),
        Value::Int(value) => {
            output.push(0x02);
            output.extend_from_slice(&((*value as u64) ^ (1_u64 << 63)).to_be_bytes());
        }
        Value::Float(value) => {
            output.push(0x03);
            let bits = if *value == 0.0 {
                0.0_f64.to_bits()
            } else {
                value.to_bits()
            };
            let ordered = if bits & (1_u64 << 63) == 0 {
                bits ^ (1_u64 << 63)
            } else {
                !bits
            };
            output.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Text(value) => {
            output.push(0x04);
            encode_escaped(value.as_bytes(), output);
        }
        Value::Uuid(value) => {
            output.push(0x05);
            output.extend_from_slice(value.as_bytes());
        }
        Value::Date(value) => {
            output.push(0x06);
            output.extend_from_slice(&((value.epoch_days() as u32) ^ (1_u32 << 31)).to_be_bytes());
        }
        Value::Timestamp(value) => {
            output.push(0x07);
            output.extend_from_slice(
                &((value.epoch_microseconds() as u64) ^ (1_u64 << 63)).to_be_bytes(),
            );
        }
        Value::Duration(value) => {
            output.push(0x08);
            output
                .extend_from_slice(&((value.microseconds() as u64) ^ (1_u64 << 63)).to_be_bytes());
        }
        Value::Decimal(value) => {
            output.push(0x09);
            output.extend_from_slice(&value.scale().to_be_bytes());
            output.extend_from_slice(
                &((value.coefficient() as u128) ^ (1_u128 << 127)).to_be_bytes(),
            );
        }
        Value::Bytes(value) => {
            output.push(0x0a);
            encode_escaped(value.as_slice(), output);
        }
        Value::Named { type_id, value } => {
            output.push(0x0b);
            output.extend_from_slice(&type_id.to_be_bytes());
            encode_ordered_value(value, output, depth + 1)?;
        }
        Value::Enum(value) => {
            output.push(0x0c);
            output.extend_from_slice(&value.id.to_be_bytes());
            encode_escaped(value.variant.as_bytes(), output);
            encode_ordered_items(&value.args, output, depth)?;
        }
        Value::Record(fields) => {
            output.push(0x0d);
            output.extend_from_slice(&(fields.len() as u64).to_be_bytes());
            for (name, value) in fields {
                encode_escaped(name.as_bytes(), output);
                encode_ordered_value(value, output, depth + 1)?;
            }
        }
        Value::Tuple(values) => {
            output.push(0x0e);
            encode_ordered_items(values, output, depth)?;
        }
        Value::List(values) => {
            output.push(0x0f);
            encode_ordered_items(values, output, depth)?;
        }
        Value::Map(entries) => {
            output.push(0x11);
            output.extend_from_slice(&(entries.len() as u64).to_be_bytes());
            for (key, value) in entries {
                encode_escaped(key.as_bytes(), output);
                encode_ordered_value(value, output, depth + 1)?;
            }
        }
        Value::Option(None) => output.extend_from_slice(&[0x10, 0x00]),
        Value::Option(Some(value)) => {
            output.extend_from_slice(&[0x10, 0x01]);
            encode_ordered_value(value, output, depth + 1)?;
        }
    }
    Ok(())
}

fn encode_ordered_items(values: &[Value], output: &mut Vec<u8>, depth: usize) -> Result<()> {
    output.extend_from_slice(&(values.len() as u64).to_be_bytes());
    for value in values {
        encode_ordered_value(value, output, depth + 1)?;
    }
    Ok(())
}

fn encode_escaped(bytes: &[u8], output: &mut Vec<u8>) {
    for byte in bytes {
        if *byte == 0 {
            output.extend_from_slice(&[0, 0xff]);
        } else {
            output.push(*byte);
        }
    }
    output.extend_from_slice(&[0, 0]);
}

fn elapsed_micros(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn usize_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn map_bytes(values: &BTreeMap<Vec<u8>, Vec<u8>>) -> u64 {
    values
        .iter()
        .map(|(key, value)| usize_u64(key.len()).saturating_add(usize_u64(value.len())))
        .fold(0, u64::saturating_add)
}

fn set_bytes(values: &BTreeSet<Vec<u8>>) -> u64 {
    values
        .iter()
        .map(|value| usize_u64(value.len()))
        .fold(0, u64::saturating_add)
}

fn resolve_path(path: PathBuf) -> Result<PathBuf> {
    match std::fs::canonicalize(&path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(&path).is_ok() {
                Err(Error::new(
                    "E_CONFIG",
                    "database path must not be a dangling symbolic link",
                ))
            } else {
                Ok(path)
            }
        }
        Err(error) => Err(Error::new(
            "E_IO",
            format!("resolve database path: {error}"),
        )),
    }
}

fn open_error(error: redb::DatabaseError) -> Error {
    if matches!(error, redb::DatabaseError::DatabaseAlreadyOpen) {
        Error::new("E_BUSY", "database file is already in use")
    } else {
        Error::new("E_STORAGE", format!("open redb database: {error}"))
    }
}

fn storage_error(context: &str, error: impl std::fmt::Display) -> Error {
    Error::new("E_STORAGE", format!("{context}: {error}"))
}

fn compaction_proof_path(database: &Path) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(".unionid-compact-proof.json");
    PathBuf::from(path)
}

fn compaction_proof_payload_with_file(
    database: &Database,
    storage: StorageVersions,
    compaction_token: [u8; 32],
    file: CompactionFileIdentity,
) -> CompactionProofPayload {
    let meta = database.durable_meta();
    CompactionProofPayload {
        database_id: URL_SAFE_NO_PAD.encode(meta.cursor_instance_id),
        sequence: meta.sequence,
        schema_revision: meta.schema_revision,
        schema_hash: meta.schema_hash,
        storage,
        compaction_token: URL_SAFE_NO_PAD.encode(compaction_token),
        file,
    }
}

fn compaction_file_identity(path: &Path) -> Result<CompactionFileIdentity> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| Error::new("E_IO", format!("inspect compacted database: {error}")))?;
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt;
        (Some(metadata.dev()), Some(metadata.ino()))
    };
    #[cfg(not(unix))]
    let (device, inode) = (None, None);
    #[cfg(target_os = "macos")]
    let generation = {
        use std::os::macos::fs::MetadataExt as DarwinMetadataExt;
        Some(DarwinMetadataExt::st_gen(&metadata))
    };
    #[cfg(not(target_os = "macos"))]
    let generation = None;

    Ok(CompactionFileIdentity {
        length: metadata.len(),
        device,
        inode,
        generation,
    })
}

fn compaction_proof_bytes(payload: &CompactionProofPayload) -> Result<Vec<u8>> {
    serde_json::to_vec(payload).map_err(|error| {
        Error::new(
            "E_STORAGE",
            format!("encode compaction proof payload: {error}"),
        )
    })
}

fn sign_compaction_proof(database: &Database, payload: &CompactionProofPayload) -> Result<String> {
    let bytes = compaction_proof_bytes(payload)?;
    let secret = database.durable_meta().cursor_secret;
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret)
        .map_err(|_| Error::new("E_STORAGE", "invalid compaction proof secret"))?;
    mac.update(COMPACTION_PROOF_DOMAIN);
    mac.update(&bytes);
    Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn verify_compaction_proof(
    database: &Database,
    payload: &CompactionProofPayload,
    signature: &str,
) -> bool {
    let Ok(bytes) = compaction_proof_bytes(payload) else {
        return false;
    };
    let Ok(signature) = URL_SAFE_NO_PAD.decode(signature) else {
        return false;
    };
    let secret = database.durable_meta().cursor_secret;
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(&secret) else {
        return false;
    };
    mac.update(COMPACTION_PROOF_DOMAIN);
    mac.update(&bytes);
    mac.verify_slice(&signature).is_ok()
}

fn read_compaction_proof(path: &Path) -> Option<CompactionProofEnvelope> {
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_COMPACTION_PROOF_BYTES {
        return None;
    }
    serde_json::from_reader(BufReader::new(file)).ok()
}

fn write_compaction_proof(path: &Path, proof: &CompactionProofEnvelope) -> Result<()> {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        COMPACTION_PROOF_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = PathBuf::from(name);
    let result = (|| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, proof)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        std::fs::rename(&temp, path)?;
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)?.sync_all()?;
        Ok::<_, std::io::Error>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(|error| Error::new("E_IO", format!("publish compaction proof: {error}")))
}

fn sync_parent_directory(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| Error::new("E_IO", format!("sync database directory: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_header_rejects_unknown_metadata_before_business_decoding() {
        let root = std::env::temp_dir().join(format!(
            "unionid-header-rejection-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        for case in ["capability", "codec", "version", "missing"] {
            let path = root.join(format!("{case}.redb"));
            let mut engine = crate::Engine::open_redb(&path).unwrap();
            assert!(
                engine
                    .execute(
                        "struct Item {id: int}\ntable items: Item {key id}\ninsert items {id: 1}"
                    )
                    .ok
            );
            engine.upgrade_storage(14).unwrap();
            drop(engine);
            let raw = RedbDatabase::create(&path).unwrap();
            let transaction = raw.begin_write().unwrap();
            let invalid_header;
            {
                let mut meta = transaction.open_table(META).unwrap();
                let original = meta
                    .get(STORAGE_HEADER_KEY)
                    .unwrap()
                    .unwrap()
                    .value()
                    .to_vec();
                invalid_header = match case {
                    "capability" => Some(
                        [
                            &original[..6],
                            String::from_utf8(original[6..].to_vec())
                                .unwrap()
                                .replace("partial_unique_index", "future_feature")
                                .as_bytes(),
                        ]
                        .concat(),
                    ),
                    "codec" => Some(
                        [
                            &original[..6],
                            String::from_utf8(original[6..].to_vec())
                                .unwrap()
                                .replace("\"catalog\":6", "\"catalog\":99")
                                .as_bytes(),
                        ]
                        .concat(),
                    ),
                    "version" => {
                        let mut bytes = original;
                        bytes[5] = 99;
                        Some(bytes)
                    }
                    "missing" => None,
                    _ => unreachable!(),
                };
                if let Some(bytes) = &invalid_header {
                    meta.insert(STORAGE_HEADER_KEY, bytes.as_slice()).unwrap();
                } else {
                    meta.remove(STORAGE_HEADER_KEY).unwrap();
                }
            }
            let catalog_key;
            {
                let mut catalog = transaction.open_table(GENERATION_CATALOG).unwrap();
                catalog_key = catalog
                    .iter()
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .0
                    .value()
                    .to_vec();
                catalog
                    .insert(
                        catalog_key.as_slice(),
                        b"invalid business catalog".as_slice(),
                    )
                    .unwrap();
            }
            transaction.commit().unwrap();
            drop(raw);
            for read_only in [true, false] {
                let opened = if read_only {
                    crate::Engine::open_redb_read_only(&path)
                } else {
                    crate::Engine::open_redb(&path)
                };
                let error = match opened {
                    Ok(_) => {
                        panic!("case={case}, read_only={read_only}: unknown metadata accepted")
                    }
                    Err(error) => error,
                };
                assert_eq!(error.code, "E_STORAGE");
                let expected = match case {
                    "capability" => "unsupported required capability",
                    "codec" => "unsupported capability/codec profile",
                    "version" => "unsupported header codec",
                    "missing" => "missing storage_header",
                    _ => unreachable!(),
                };
                assert!(
                    error.message.contains(expected),
                    "case={case}, read_only={read_only}: {error}"
                );
            }
            let raw = RedbDatabase::create(&path).unwrap();
            let transaction = raw.begin_read().unwrap();
            let meta = transaction.open_table(META).unwrap();
            assert_eq!(
                meta.get(STORAGE_HEADER_KEY)
                    .unwrap()
                    .map(|value| value.value().to_vec()),
                invalid_header
            );
            assert_eq!(
                transaction
                    .open_table(GENERATION_CATALOG)
                    .unwrap()
                    .get(catalog_key.as_slice())
                    .unwrap()
                    .unwrap()
                    .value(),
                b"invalid business catalog"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "invoked by native_header_commit_exit_preserves_complete_states"]
    fn native_header_commit_exit_child() {
        let path = std::env::var_os("UNIONID_HEADER_EXIT_DB").unwrap();
        let install = std::env::var("UNIONID_HEADER_EXIT_INSTALL").unwrap() == "true";
        let after = std::env::var("UNIONID_HEADER_EXIT_AFTER").unwrap() == "true";
        let engine = crate::Engine::open_redb(&path).unwrap();
        let mut candidate = engine.database_snapshot().unwrap();
        candidate.sequence += 1;
        drop(engine);
        let (mut store, _, receipts, source, _) = RedbStore::open(&path).unwrap();
        drop(source);
        store.header_commit_exit = Some(after);
        if install {
            store
                .install_capabilities(&candidate, &receipts, &["typed_references".into()])
                .unwrap();
        } else {
            store.upgrade(&candidate, &receipts, 14).unwrap();
        }
        panic!("commit boundary exit hook did not execute");
    }

    #[test]
    fn native_header_commit_exit_preserves_complete_states() {
        let root = std::env::temp_dir().join(format!(
            "unionid-header-commit-exit-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        // Four legacy adapters and one native capability installation share
        // the same commit-boundary proof, without a feature Cartesian product.
        for format in [10, 11, 12, 13, 14] {
            for after in [false, true] {
                let path = root.join(format!("{format}-{after}.redb"));
                let archive = root.join(format!("archive-{format}-{after}"));
                let mut engine = crate::Engine::open_redb(&path).unwrap();
                let reply = engine.execute("struct Item {id: int, label: text}\ntable items: Item {key id}\ncreate unique index items (label)\ninsert many items [{id: 1, label: \"one\"}, {id: 2, label: \"two\"}]\ndelete items | filter id == 1\ninsert items {id: 3, label: \"three\"}");
                assert!(reply.ok, "{:?}", reply.error);
                engine
                    .apply_migrations(&[MigrationFile::parse(
                        "migration add_note {add field Item.note text = \"kept\"}",
                    )
                    .unwrap()])
                    .unwrap();
                assert_eq!(engine.migration_history().len(), 1);
                let request = crate::protocol::Request::query(
                    "header-upgrade-attempt",
                    "update items | filter id == 2 | set note = \"receipt\" | returning {id, note}",
                )
                .with_version(crate::protocol::PRODUCTION_VERSION)
                .unwrap()
                .with_idempotency_key("header-upgrade-effect")
                .unwrap();
                let response = crate::server::execute_protocol_request(&mut engine, request);
                assert!(response.ok, "{:?}", response.error);
                if matches!(format, 12 | 13) {
                    engine.upgrade_storage(12).unwrap();
                } else if format == 14 {
                    engine.upgrade_storage(14).unwrap();
                }
                drop(engine);
                if matches!(format, 11 | 13 | 14) {
                    crate::backup::incremental::init(&path, &archive, Default::default()).unwrap();
                }
                let engine = crate::Engine::open_redb(&path).unwrap();
                let before = engine.database_snapshot().unwrap();
                drop(engine);
                let (store, _, receipts, source, _) = RedbStore::open(&path).unwrap();
                let before_meta = store.committed.meta.clone();
                let before_layout = store.committed.layout;
                let before_generation = store.committed.generation;
                assert_eq!(receipts.len(), 1);
                drop(source);
                drop(store);
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--ignored",
                        "--exact",
                        "--nocapture",
                        "redb_storage::tests::native_header_commit_exit_child",
                    ])
                    .env("UNIONID_HEADER_EXIT_DB", &path)
                    .env("UNIONID_HEADER_EXIT_INSTALL", (format == 14).to_string())
                    .env("UNIONID_HEADER_EXIT_AFTER", after.to_string())
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&child.stdout);
                let stderr = String::from_utf8_lossy(&child.stderr);
                assert!(
                    child.status.code() == Some(if after { 74 } else { 73 })
                        && stdout.contains("running 1 test"),
                    "format={format}, after={after}, status={:?}, stdout={stdout}, stderr={stderr}",
                    child.status
                );
                let mut engine = crate::Engine::open_redb(&path).unwrap();
                engine.check_integrity().unwrap();
                let actual = engine.database_snapshot().unwrap();
                let mut expected = before.clone();
                if after {
                    expected.sequence += 1;
                }
                assert_eq!(
                    serde_json::to_value(&actual).unwrap(),
                    serde_json::to_value(&expected).unwrap()
                );
                drop(engine);
                let (store, _, restored_receipts, source, _) = RedbStore::open(&path).unwrap();
                let mut expected_meta = before_meta;
                if after {
                    expected_meta.sequence += 1;
                }
                assert_eq!(store.committed.meta, expected_meta);
                assert_eq!(store.committed.generation, before_generation);
                assert_eq!(
                    serde_json::to_value(&restored_receipts).unwrap(),
                    serde_json::to_value(&receipts).unwrap()
                );
                let expected_layout = if !after {
                    before_layout
                } else if format == 14 {
                    before_layout
                        .install_capabilities(&["typed_references".into()])
                        .unwrap()
                } else {
                    before_layout.to_header_layout().unwrap()
                };
                assert_eq!(store.committed.layout, expected_layout);
                drop(source);
                drop(store);
                if matches!(format, 11 | 13 | 14) {
                    crate::backup::incremental::export(&path, &archive, Default::default())
                        .unwrap();
                    crate::backup::incremental::verify(&archive, Default::default()).unwrap();
                    let target = root.join(format!("restored-{format}-{after}.redb"));
                    crate::backup::incremental::restore(
                        &archive,
                        &target,
                        expected.sequence,
                        Default::default(),
                    )
                    .unwrap();
                    let mut recovered = crate::Engine::open_redb(&target).unwrap();
                    recovered.check_integrity().unwrap();
                    assert_eq!(
                        serde_json::to_value(recovered.database_snapshot().unwrap()).unwrap(),
                        serde_json::to_value(expected).unwrap()
                    );
                    if after {
                        let target = root.join(format!("before-{format}.redb"));
                        crate::backup::incremental::restore(
                            &archive,
                            &target,
                            before.sequence,
                            Default::default(),
                        )
                        .unwrap();
                        let mut recovered = crate::Engine::open_redb(&target).unwrap();
                        recovered.check_integrity().unwrap();
                        assert_eq!(
                            serde_json::to_value(recovered.database_snapshot().unwrap()).unwrap(),
                            serde_json::to_value(before).unwrap()
                        );
                    }
                }
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn cached_test_row(id: RowId) -> Arc<crate::model::Row> {
        Arc::new(crate::model::Row {
            id,
            fields: BTreeMap::new(),
        })
    }

    #[test]
    fn snapshot_row_cache_is_strictly_byte_bounded_and_lru() {
        let mut cache = SnapshotRowCache::default();
        let entry_bytes = 12 * 1024 * 1024;
        cache.insert((1, 1), cached_test_row(1), entry_bytes);
        cache.insert((1, 2), cached_test_row(2), entry_bytes);
        assert!(cache.get((1, 1)).is_some());
        cache.insert((1, 3), cached_test_row(3), entry_bytes);

        assert!(cache.bytes <= SNAPSHOT_ROW_CACHE_MAX_BYTES);
        assert!(cache.get((1, 1)).is_some());
        assert!(cache.get((1, 2)).is_none());
        assert!(cache.get((1, 3)).is_some());

        let before = cache.bytes;
        cache.insert((1, 4), cached_test_row(4), SNAPSHOT_ROW_CACHE_MAX_BYTES + 1);
        assert_eq!(cache.bytes, before);
        assert!(cache.get((1, 4)).is_none());
    }

    #[test]
    fn generation_key_codec_has_stable_prefixes_and_rejects_malformed_input() {
        let encoded = encode_generation_key(1, &[0xaa, 0xbb]).unwrap();
        assert_eq!(
            encoded,
            [
                b'U', b'I', b'D', b'G', 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xaa, 0xbb,
            ]
        );
        assert_eq!(decode_generation_key(&encoded, 1).unwrap(), [0xaa, 0xbb]);
        assert!(generation_prefix(1).unwrap() < generation_prefix(2).unwrap());
        let (lower, upper) = generation_bounds(1).unwrap();
        assert_eq!(lower, Bound::Included(generation_prefix(1).unwrap()));
        assert_eq!(upper, Bound::Excluded(generation_prefix(2).unwrap()));

        assert!(encode_generation_key(0, b"row").is_err());
        assert!(decode_generation_key(&encoded[..13], 1).is_err());
        let mut unknown_version = encoded.clone();
        unknown_version[5] = 2;
        assert!(decode_generation_key(&unknown_version, 1).is_err());
        assert!(decode_generation_key(&encoded, 2).is_err());
    }

    #[test]
    fn maintenance_manifest_codec_round_trips_and_rejects_unknown_versions() {
        let manifest = MaintenanceManifest {
            state: MaintenanceState::Building,
            source: GenerationRef::Legacy0,
            target: GenerationRef::Generated(1),
            database_instance: [7; 16],
            migration_id: "m0001".into(),
            migration_parent: None,
            migration_checksum: "sha256:test".into(),
            source_schema_revision: 0,
            source_schema_hash: "sha256:source".into(),
            source_sequence: 0,
            target_schema_revision: 1,
            target_schema_hash: "sha256:target".into(),
            target_catalog_digest: "sha256:catalog".into(),
            checkpoint: None,
            source_rows_seen: 0,
            target_rows_written: 0,
            index_entries_written: 0,
            logical_bytes: 0,
            rolling_digest: empty_rolling_digest(),
            executor_version: MAINTENANCE_EXECUTOR_VERSION,
            created_at_unix_ms: 1,
            updated_at_unix_ms: 1,
        };
        let encoded = encode_maintenance_manifest(&manifest).unwrap();
        assert_eq!(decode_maintenance_manifest(&encoded).unwrap(), manifest);
        let mut unknown_version = encoded;
        unknown_version[5] = 2;
        assert!(decode_maintenance_manifest(&unknown_version).is_err());
    }

    #[test]
    fn maintenance_checkpoint_reopens_conflicts_and_aborts_without_reusing_generation() {
        let path = std::env::temp_dir().join(format!(
            "unionid-maintenance-{}-{}.redb",
            std::process::id(),
            maintenance_time_ms().unwrap()
        ));
        let empty = Database::default();
        let mut source_database = Database::default();
        let mut source = String::from(
            "type Item =\n  id int\n  value int\ntable items Item\n  key id\ninsert many items [",
        );
        for id in 0..1_100 {
            if id > 0 {
                source.push_str(", ");
            }
            source.push_str(&format!("{{id = {id}, value = {id}}}"));
        }
        source.push(']');
        execute(&mut source_database, &source);
        let file =
            MigrationFile::parse("migration m0001_enabled\n  add field Item.enabled bool = true\n")
                .unwrap();
        let target = source_database
            .migration_target(&file.id, &file.steps)
            .unwrap();
        {
            let (mut store, _, _, _, _) = RedbStore::open(&path).unwrap();
            store
                .commit(&empty, &source_database, &ReceiptMap::new())
                .unwrap();
            let (_, row_source) = store.committed_view(&source_database).unwrap();
            let started = store
                .start_maintenance(&source_database, &target, &file)
                .unwrap();
            assert_eq!(started.target_generation, 2);
            let mut cursor = row_source.scan_rows("items").unwrap();
            let mut observation = ExecutionObservation::default();
            let batch = cursor.next_batch(None, &mut observation).unwrap().unwrap();
            assert_eq!(batch.rows.len(), SOURCE_BATCH_MAX_ROWS);
            let target_batch = source_database
                .migrate_table_batch(&file.id, &file.steps, "items", &batch.rows)
                .unwrap();
            let table_id = match source_database
                .durable_table_catalog_entry("items")
                .unwrap()
            {
                DurableCatalogEntry::Table(table) => table.id,
                _ => unreachable!(),
            };
            let checkpoint = (table_id, batch.rows.last().unwrap().id);
            let progress = store
                .append_maintenance_batch(&file, &target_batch, checkpoint, batch.rows.len())
                .unwrap();
            assert_eq!(progress.source_rows_seen, SOURCE_BATCH_MAX_ROWS as u64);
            assert_eq!(progress.checkpoint, Some(checkpoint));
            drop(cursor);
            drop(row_source);
        }

        {
            let (mut store, _, _, _, _) = RedbStore::open(&path).unwrap();
            let progress = store.maintenance_info().unwrap().unwrap();
            assert_eq!(progress.state, MaintenanceState::Building);
            assert_eq!(progress.source_rows_seen, SOURCE_BATCH_MAX_ROWS as u64);
            let changed = MigrationFile::parse(
                "migration m0001_enabled\n  add field Item.enabled bool = false\n",
            )
            .unwrap();
            let error = store
                .append_maintenance_batch(&changed, &target, (1, 1), 1)
                .unwrap_err()
                .into_error();
            assert_eq!(error.code, "E_MAINTENANCE_CONFLICT");
        }

        {
            let mut engine = crate::Engine::open_redb(&path).unwrap();
            let progress = engine.introspection().maintenance.unwrap();
            assert_eq!(progress.phase, crate::MigrationMaintenancePhase::Building);
            assert_eq!(progress.source_rows_seen, SOURCE_BATCH_MAX_ROWS as u64);
            let timeout = engine
                .apply_migrations_until(std::slice::from_ref(&file), std::time::Instant::now())
                .unwrap_err();
            assert_eq!(timeout.code, "E_TIMEOUT");
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            let control = crate::control::ExecutionControl::cancellable(
                std::time::Instant::now() + std::time::Duration::from_secs(1),
                cancelled,
                None,
            );
            let cancelled = engine
                .apply_migrations_controlled(std::slice::from_ref(&file), Some(&control))
                .unwrap_err();
            assert_eq!(cancelled.code, "E_CANCELLED");
            assert_eq!(
                engine.introspection().maintenance.unwrap().source_rows_seen,
                SOURCE_BATCH_MAX_ROWS as u64
            );
            let changed = MigrationFile::parse(
                "migration m0001_enabled\n  add field Item.enabled bool = false\n",
            )
            .unwrap();
            let conflict = engine.apply_migrations(&[changed]).unwrap_err();
            assert_eq!(conflict.code, "E_MAINTENANCE_CONFLICT");
            assert_eq!(
                engine.introspection().maintenance.unwrap().source_rows_seen,
                SOURCE_BATCH_MAX_ROWS as u64
            );
            let rows = engine.execute("from items | take 1");
            assert!(rows.ok, "{}", rows.message);
            let rejected = engine.execute("insert items {id = 2000, value = 2000}");
            assert_eq!(rejected.error.unwrap().code, "E_MAINTENANCE_REQUIRED");
            let applied = engine
                .apply_migrations(std::slice::from_ref(&file))
                .unwrap();
            assert_eq!(applied.applied, ["m0001_enabled"]);
            assert!(engine.introspection().maintenance.is_none());
            let rows = engine.execute("from items | filter enabled == true");
            assert!(rows.ok, "{}", rows.message);
            assert_eq!(rows.rows.len(), 1_100);
        }

        {
            let (mut store, loaded, _, _, _) = RedbStore::open(&path).unwrap();
            let next = MigrationFile::parse(
                "migration m0002_tag\n  parent m0001_enabled\n  add field Item.tag int = 0\n",
            )
            .unwrap();
            let target = loaded.migration_target(&next.id, &next.steps).unwrap();
            let restarted = store.start_maintenance(&loaded, &target, &next).unwrap();
            assert_eq!(restarted.target_generation, 3);
        }
        {
            let mut read_only = crate::Engine::open_redb_read_only(&path).unwrap();
            assert_eq!(read_only.abort_migration().unwrap_err().code, "E_READ_ONLY");
            assert_eq!(
                read_only.introspection().maintenance.unwrap().migration_id,
                "m0002_tag"
            );
        }
        {
            let mut engine = crate::Engine::open_redb(&path).unwrap();
            let aborted = engine.abort_migration().unwrap();
            assert_eq!(aborted.migration_id.as_deref(), Some("m0002_tag"));
        }
        {
            let (mut store, loaded, _, _, _) = RedbStore::open(&path).unwrap();
            let next = MigrationFile::parse(
                "migration m0002_tag\n  parent m0001_enabled\n  add field Item.tag int = 0\n",
            )
            .unwrap();
            let target = loaded.migration_target(&next.id, &next.steps).unwrap();
            let restarted = store.start_maintenance(&loaded, &target, &next).unwrap();
            assert_eq!(restarted.target_generation, 4);
            store.begin_maintenance_abort().unwrap();
            while !store.reclaim_maintenance_step().unwrap() {}
        }
        let _ = std::fs::remove_file(path);
    }

    fn execute(database: &mut Database, source: &str) {
        let statements = crate::syntax::parse(source).unwrap();
        let changes_schema = statements
            .iter()
            .any(|statement| statement.statement.changes_schema());
        for statement in statements {
            database.execute(statement.statement).unwrap();
        }
        if changes_schema {
            database.advance_schema_revision().unwrap();
        }
        database.sequence += 1;
    }

    #[test]
    fn delta_plan_only_contains_changed_stable_keys() {
        let mut previous = Database::default();
        execute(
            &mut previous,
            "type Entry =\n  id int\n  label text\ntable entries Entry\n  key id\ncreate index entries (label)\ninsert entries {id = 1, label = \"one\"}\ninsert entries {id = 2, label = \"two\"}",
        );
        let unchanged = PreparedDelta::new(&previous, &previous).unwrap();
        assert!(unchanged.catalog.deletes.is_empty());
        assert!(unchanged.catalog.writes.is_empty());
        assert!(unchanged.rows.deletes.is_empty());
        assert!(unchanged.rows.writes.is_empty());
        assert!(unchanged.secondary_indexes.deletes.is_empty());
        assert!(unchanged.secondary_indexes.inserts.is_empty());

        let mut next = previous.clone();
        execute(
            &mut next,
            "update entries | filter id == 1 | set label = \"changed\"\ndelete entries | filter id == 2\ninsert entries {id = 3, label = \"three\"}",
        );
        let delta = PreparedDelta::new(&previous, &next).unwrap();
        assert_eq!(delta.catalog.deletes.len(), 0);
        assert_eq!(delta.catalog.writes.len(), 1);
        assert_eq!(delta.rows.deletes.len(), 1);
        assert_eq!(delta.rows.writes.len(), 2);
        assert_eq!(delta.secondary_indexes.deletes.len(), 3);
        assert_eq!(delta.secondary_indexes.inserts.len(), 3);
    }

    #[test]
    fn incremental_plan_matches_full_state_diff_for_row_only_batch() {
        let mut previous = Database::default();
        execute(
            &mut previous,
            "type Entry =\n  id int\n  label text\ntable entries Entry\n  key id\ncreate index entries (label)\ninsert entries {id = 1, label = \"one\"}\ninsert entries {id = 2, label = \"two\"}",
        );
        let _ = previous.take_write_set();
        let receipts = ReceiptMap::new();
        let committed_state =
            PreparedState::new(&previous, &receipts, StorageLayout::production()).unwrap();
        let committed = DurableHead::from_prepared(&committed_state);

        let mut next = previous.clone();
        execute(
            &mut next,
            "update entries | filter id == 1 | set label = \"changed\"\ndelete entries | filter id == 2\ninsert entries {id = 3, label = \"three\"}",
        );
        let writes = next.take_write_set();
        let incremental =
            PreparedDelta::incremental(&previous, &receipts, &next, &committed, &receipts, &writes)
                .unwrap();
        let complete = PreparedState::new(&next, &receipts, StorageLayout::production()).unwrap();
        let mut full = PreparedDelta::between(&committed_state, &complete);
        assert_eq!(
            incremental.expected_meta.as_ref().unwrap().0,
            committed.meta
        );
        full.expected_meta = incremental.expected_meta.clone();

        assert_eq!(incremental, full);
    }

    #[test]
    fn retained_native_journal_keeps_capability_requirements_after_schema_removal() {
        let root = std::env::temp_dir().join(format!(
            "unionid-native-journal-capabilities-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("source.redb");
        let mut memory = crate::Engine::memory();
        assert!(memory.execute("struct Item {id: int, tags: Map<text, int>}\ntable items: Item {key id}\ninsert items {id: 1, tags: map {\"k\": 1}}").ok);
        let header = StorageHeader::encode_transport(StorageLayout::from_header_profile(
            true, false, false, false,
        ))
        .unwrap();
        drop(
            crate::Engine::restore_redb_with_header(
                path.clone(),
                memory.database_snapshot().unwrap(),
                ReceiptMap::new(),
                Some(header),
            )
            .unwrap(),
        );
        crate::backup::incremental::init(&path, root.join("archive"), Default::default()).unwrap();
        let mut engine = crate::Engine::open_redb(&path).unwrap();
        assert!(
            engine
                .execute("update items | set tags = map {\"k\": 2}")
                .ok
        );
        let response = engine.execute("migration remove_tags {drop field Item.tags}");
        assert!(response.ok, "{:?}", response.error);
        assert!(!engine.database_snapshot().unwrap().requires_map_storage());
        engine.check_integrity().unwrap();
        drop(engine);
        let (store, metadata, _, _, _) = RedbStore::open(&path).unwrap();
        assert!(!metadata.requires_map_storage());
        let transaction = store.database.begin_read().unwrap();
        let journal = transaction.open_table(BACKUP_JOURNAL).unwrap();
        let state = store.committed.journal.as_ref().unwrap();
        validate_journal_records(&journal, state, store.committed.layout).unwrap();
        let cleared = StorageLayout::from_header_profile(false, false, false, true);
        let error = validate_journal_records(&journal, state, cleared).unwrap_err();
        assert_eq!(error.code, "E_STORAGE");
        assert!(error.message.contains("retained journal header"), "{error}");
        drop(journal);
        drop(transaction);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn backup_journal_commit_has_stable_sequence_ordinals_and_checksum() {
        let mut previous = Database::default();
        execute(
            &mut previous,
            "type Entry =\n  id int\n  label text\ntable entries Entry\n  key id\ninsert entries {id = 1, label = \"one\"}",
        );
        let mut next = previous.clone();
        execute(
            &mut next,
            "update entries | filter id == 1 | set label = \"two\"",
        );
        let receipts = ReceiptMap::new();
        let previous = PreparedState::new(
            &previous,
            &receipts,
            StorageLayout::production().with_journal().unwrap(),
        )
        .unwrap();
        let next = PreparedState::new(
            &next,
            &receipts,
            StorageLayout::production().with_journal().unwrap(),
        )
        .unwrap();
        let delta = PreparedDelta::between(&previous, &next);
        let baseline = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let state = JournalState {
            version: JOURNAL_CODEC_VERSION,
            chain_id: "golden".into(),
            baseline_sequence: 1,
            exported_sequence: 1,
            exported_checksum: baseline.into(),
            head_checksum: baseline.into(),
            first_retained_sequence: None,
            last_retained_sequence: None,
            commit_count: 0,
            expanded_bytes: 0,
            max_commits: 10,
            max_bytes: 1_000_000,
        };
        let append = delta.prepare_journal_append(&state).unwrap();
        let keys = append
            .records
            .iter()
            .map(|(key, _)| decode_journal_key(key).unwrap())
            .collect::<Vec<_>>();
        let kinds = append
            .records
            .iter()
            .map(|(_, value)| decode_journal_record(value).unwrap().0)
            .collect::<Vec<_>>();
        assert_eq!(keys, [(2, 0), (2, 1), (2, 2)]);
        assert_eq!(kinds, [16, 20, 25]);
        assert_eq!(
            append.state.head_checksum,
            "sha256:6f5c9f297b0a96da14493d889bed6dc8e0af47739fb3afbd917bda375e297f82"
        );
        assert_eq!(append.state.commit_count, 1);
        assert_eq!(append.state.first_retained_sequence, Some(2));
        assert_eq!(append.state.last_retained_sequence, Some(2));
        assert_eq!(append.state.expanded_bytes, append.encoded_bytes);
    }

    #[test]
    fn scalar_index_keys_preserve_scalar_order_and_zero_bytes() {
        fn payload(value: Value) -> Vec<u8> {
            let key = encode_index_key(
                &Database::default(),
                7,
                &value,
                11,
                SCALAR_INDEX_KEY_VERSION,
            )
            .unwrap();
            key[14..key.len() - 8].to_vec()
        }

        assert!(payload(Value::Int(-1)) < payload(Value::Int(0)));
        assert!(payload(Value::Int(0)) < payload(Value::Int(1)));
        assert!(payload(Value::Text("a".into())) < payload(Value::Text("a\0".into())));
        assert!(
            payload(Value::Bytes(crate::scalars::Bytes::new(vec![0]).unwrap()))
                < payload(Value::Bytes(
                    crate::scalars::Bytes::new(vec![0, 1]).unwrap()
                ))
        );
        assert!(
            payload(Value::Decimal(
                crate::scalars::Decimal::new(-1, 6, 2).unwrap()
            )) < payload(Value::Decimal(
                crate::scalars::Decimal::new(1, 6, 2).unwrap()
            ))
        );
    }
}

#[cfg(test)]
mod reference_codec_tests {
    use super::*;

    #[test]
    fn bounded_integrity_rejects_missing_extra_and_orphan_reference_postings() {
        let mut engine = crate::Engine::memory();
        let response = engine.execute(
            r#"struct Parent {id: int}
struct Child {id: int, parent: Option<int>, active: bool, email: text}
table parents: Parent {key id}
table children: Child {key id}
create index children (parent)
create unique index children (email) if active == true
create reference children (parent) references parents (id)
insert many parents [{id: 7}, {id: 8}]
insert many children [
  {id: 1, parent: Some(7), active: true, email: "shared"},
  {id: 2, parent: Some(7), active: false, email: "shared"},
  {id: 3, parent: None, active: false, email: "shared"}
]"#,
        );
        assert!(response.ok, "{}", response.message);
        let db = engine.database_snapshot().unwrap();
        let metadata = db.metadata_only().unwrap();
        let reference = db
            .durable_catalog_entries()
            .into_iter()
            .find_map(|entry| match entry {
                DurableCatalogEntry::Reference(reference) => Some(reference),
                _ => None,
            })
            .unwrap();
        let reference_key =
            encode_index_key(&db, reference.id, &Value::Int(7), 0, MAP_INDEX_KEY_VERSION).unwrap();
        let ordinary = db
            .durable_catalog_entries()
            .into_iter()
            .find_map(|entry| match entry {
                DurableCatalogEntry::Index { table, definition }
                    if table == "children"
                        && definition.effective_components()[0].column == "parent" =>
                {
                    Some(definition)
                }
                _ => None,
            })
            .unwrap();
        let partial = db
            .durable_catalog_entries()
            .into_iter()
            .find_map(|entry| match entry {
                DurableCatalogEntry::Index { table, definition }
                    if table == "children"
                        && definition.effective_components()[0].column == "email" =>
                {
                    Some(definition)
                }
                _ => None,
            })
            .unwrap();
        let original_rows = db
            .durable_rows_with_codec(MAP_VALUE_CODEC_VERSION)
            .unwrap()
            .into_iter()
            .map(|(table, row, value)| (encode_row_key(table, row), value))
            .collect::<BTreeMap<_, _>>();
        let original_indexes = db
            .durable_secondary_indexes()
            .unwrap()
            .into_iter()
            .map(|(index, value, row)| {
                encode_index_key(&db, index, &value, row, MAP_INDEX_KEY_VERSION).unwrap()
            })
            .collect::<BTreeSet<_>>();
        for generation in [GenerationRef::Legacy0, GenerationRef::Generated(1)] {
            for corruption in [
                "valid",
                "ordinary_missing",
                "partial_excluded",
                "missing",
                "wrong_key",
                "missing_source",
                "optional_none",
                "unknown_reference",
                "orphan",
                "dangling_target",
            ] {
                let mut row_entries = original_rows.clone();
                let mut index_entries = original_indexes.clone();
                match corruption {
                    "ordinary_missing" => {
                        index_entries.remove(
                            &encode_index_key(
                                &db,
                                ordinary.id,
                                &Value::Option(Some(Box::new(Value::Int(7)))),
                                0,
                                MAP_INDEX_KEY_VERSION,
                            )
                            .unwrap(),
                        );
                    }
                    "partial_excluded" => {
                        index_entries.insert(
                            encode_index_key(
                                &db,
                                partial.id,
                                &Value::Text("shared".into()),
                                1,
                                MAP_INDEX_KEY_VERSION,
                            )
                            .unwrap(),
                        );
                    }
                    "missing" => {
                        index_entries.remove(&reference_key);
                    }
                    "wrong_key" => {
                        index_entries.insert(
                            encode_index_key(
                                &db,
                                reference.id,
                                &Value::Int(8),
                                0,
                                MAP_INDEX_KEY_VERSION,
                            )
                            .unwrap(),
                        );
                    }
                    "missing_source" => {
                        index_entries.insert(
                            encode_index_key(
                                &db,
                                reference.id,
                                &Value::Int(7),
                                999,
                                MAP_INDEX_KEY_VERSION,
                            )
                            .unwrap(),
                        );
                    }
                    "optional_none" => {
                        index_entries.insert(
                            encode_index_key(
                                &db,
                                reference.id,
                                &Value::Int(7),
                                2,
                                MAP_INDEX_KEY_VERSION,
                            )
                            .unwrap(),
                        );
                    }
                    "unknown_reference" => {
                        let mut key = reference_key.clone();
                        key[6..14].copy_from_slice(&u64::MAX.to_be_bytes());
                        index_entries.insert(key);
                    }
                    "orphan" | "dangling_target" => {
                        row_entries.remove(&encode_row_key(reference.target_table_id, 0));
                        if corruption == "orphan" {
                            let (_, index) = db.reference_target_index(&reference).unwrap();
                            index_entries.remove(
                                &encode_index_key(
                                    &db,
                                    index.id,
                                    &Value::Int(7),
                                    0,
                                    MAP_INDEX_KEY_VERSION,
                                )
                                .unwrap(),
                            );
                        }
                    }
                    _ => {}
                }
                let path = std::env::temp_dir().join(format!(
                    "unionid-reference-integrity-{}-{}-{}.redb",
                    std::process::id(),
                    corruption,
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ));
                let (store, _, _, _, _) = RedbStore::open(&path).unwrap();
                let tx = store.database.begin_write().unwrap();
                {
                    let mut rows = tx
                        .open_table(match generation {
                            GenerationRef::Legacy0 => ROWS,
                            _ => GENERATION_ROWS,
                        })
                        .unwrap();
                    for (key, value) in row_entries {
                        rows.insert(
                            physical_generation_key(generation, &key)
                                .unwrap()
                                .as_slice(),
                            value.as_slice(),
                        )
                        .unwrap();
                    }
                    let mut indexes = tx
                        .open_table(match generation {
                            GenerationRef::Legacy0 => SECONDARY_INDEX,
                            _ => GENERATION_INDEX,
                        })
                        .unwrap();
                    for key in index_entries {
                        indexes
                            .insert(
                                physical_generation_key(generation, &key)
                                    .unwrap()
                                    .as_slice(),
                                0_u8,
                            )
                            .unwrap();
                    }
                }
                tx.commit().unwrap();
                let result = store.validate_bounded_integrity_for(&metadata, generation);
                if corruption == "valid" {
                    let profile = result.unwrap();
                    assert!(profile.bounded);
                    assert_eq!(profile.rows_checked, 5);
                    assert_eq!(profile.index_entries_checked, original_indexes.len());
                } else {
                    assert_eq!(
                        result.unwrap_err().code,
                        "E_STORAGE",
                        "{generation:?}: {corruption}"
                    );
                }
                drop(store);
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    #[test]
    fn reference_readiness_control_preserves_building_and_can_resume() {
        use crate::control::ExecutionControl;
        use std::sync::{Arc, atomic::AtomicBool};
        let path = std::env::temp_dir().join(format!(
            "unionid-reference-ready-control-{}-{}.redb",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = {
            let mut engine = crate::Engine::open_redb(&path).unwrap();
            engine.upgrade_storage(12).unwrap();
            let response = engine.execute("struct Parent {id: int}\nstruct Child {id: int, parent: Option<int>}\ntable parents: Parent {key id}\ntable children: Child {key id}\ncreate reference children (parent) references parents (id)\ninsert parents {id: 7}\ninsert children {id: 1, parent: Some(7)}");
            assert!(response.ok, "{}", response.message);
            engine.database_snapshot().unwrap()
        };
        let file =
            MigrationFile::parse("migration enabled\n  add field Child.enabled bool = true\n")
                .unwrap();
        let target = source.migration_target(&file.id, &file.steps).unwrap();
        let (mut store, _, _, _, _) = RedbStore::open(&path).unwrap();
        let (_, row_source) = store.committed_view(&source).unwrap();
        store.start_maintenance(&source, &target, &file).unwrap();
        let mut tables = source.schema_tables();
        tables.sort_by_key(|table| table.id);
        for table in tables {
            let name = &table.name;
            let mut cursor = row_source.scan_rows(name).unwrap();
            let mut observation = ExecutionObservation::default();
            while let Some(batch) = cursor.next_batch(None, &mut observation).unwrap() {
                let transformed = source
                    .migrate_table_batch(&file.id, &file.steps, name, &batch.rows)
                    .unwrap();
                let DurableCatalogEntry::Table(table) =
                    source.durable_table_catalog_entry(name).unwrap()
                else {
                    unreachable!()
                };
                store
                    .append_maintenance_batch(
                        &file,
                        &transformed,
                        (table.id, batch.rows.last().unwrap().id),
                        batch.rows.len(),
                    )
                    .unwrap();
            }
        }
        drop(row_source);
        let before = store.maintenance_info().unwrap().unwrap();
        assert_eq!(before.state, MaintenanceState::Building);
        assert_eq!(before.source_rows_seen, 2);
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let controls = [
            (ExecutionControl::deadline(Instant::now()), "E_TIMEOUT"),
            (
                ExecutionControl::cancellable(deadline, Arc::new(AtomicBool::new(true)), None),
                "E_CANCELLED",
            ),
            (
                ExecutionControl::cancellable(
                    deadline,
                    Arc::new(AtomicBool::new(false)),
                    Some(Arc::new(AtomicBool::new(true))),
                ),
                "E_SHUTDOWN",
            ),
        ];
        for (control, code) in controls {
            let error = store
                .mark_maintenance_ready(&file, &target, Some(&control))
                .unwrap_err()
                .into_error();
            assert_eq!(error.code, code);
            // Exercise the underlying scans independently of the Ready entry gate.
            assert_eq!(
                store
                    .validate_bounded_integrity_with_reference_error(
                        &target,
                        GenerationRef::Generated(before.target_generation),
                        || Error::new("E_STORAGE", "missing target"),
                        Some(&control)
                    )
                    .unwrap_err()
                    .code,
                code
            );
            assert_eq!(
                store
                    .generation_summary(
                        GenerationRef::Generated(before.target_generation),
                        Some(&control)
                    )
                    .unwrap_err()
                    .code,
                code
            );
            let after = store.maintenance_info().unwrap().unwrap();
            assert_eq!(after.state, before.state);
            assert_eq!(after.checkpoint, before.checkpoint);
            assert_eq!(after.source_rows_seen, before.source_rows_seen);
            assert_eq!(store.committed.meta.sequence, source.sequence);
        }
        drop(store);
        let (mut reopened, loaded, _, _, _) = RedbStore::open(&path).unwrap();
        assert_eq!(loaded.schema_info(), source.schema_info());
        assert_eq!(
            reopened.maintenance_info().unwrap().unwrap().state,
            MaintenanceState::Building
        );
        let ready = reopened
            .mark_maintenance_ready(&file, &target, None)
            .unwrap();
        assert_eq!(ready.state, MaintenanceState::Ready);
        drop(reopened);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reference_catalog_requires_its_codec_and_preserves_stable_identity() {
        let mut engine = crate::Engine::memory();
        let response = engine.execute("struct Parent {id: int}\nstruct Child {id: int, parent: int}\ntable parents: Parent {key id}\ntable children: Child {key id}\ncreate reference children (parent) references parents (id)");
        assert!(response.ok, "{}", response.message);
        let database = engine.database_snapshot().unwrap();
        let entry = database
            .durable_catalog_entries()
            .into_iter()
            .find(|entry| matches!(entry, DurableCatalogEntry::Reference(_)))
            .unwrap();
        let key = encode_catalog_key(entry.kind_tag(), entry.stable_id());
        assert_eq!(
            encode_catalog_entry(&entry, PARTIAL_CATALOG_CODEC_VERSION)
                .unwrap_err()
                .code,
            "E_STORAGE_UPGRADE_REQUIRED"
        );
        for version in [
            REFERENCE_CATALOG_CODEC_VERSION,
            GENERATED_DEFAULT_CATALOG_CODEC_VERSION,
        ] {
            let encoded = encode_catalog_entry(&entry, version).unwrap();
            let decoded = decode_catalog_entry(&key, &encoded, version).unwrap();
            assert_eq!(
                serde_json::to_value(&decoded).unwrap(),
                serde_json::to_value(&entry).unwrap()
            );
        }
        let encoded = encode_catalog_entry(&entry, REFERENCE_CATALOG_CODEC_VERSION).unwrap();
        for version in [
            PARTIAL_CATALOG_CODEC_VERSION,
            GENERATED_DEFAULT_CATALOG_CODEC_VERSION + 1,
        ] {
            let mut forged = encoded.clone();
            forged[4..6].copy_from_slice(&version.to_be_bytes());
            assert_eq!(
                decode_catalog_entry(&key, &forged, version)
                    .unwrap_err()
                    .code,
                "E_STORAGE"
            );
        }
    }
}
