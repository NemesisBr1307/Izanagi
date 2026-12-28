pub mod index;
pub mod recovery;
pub mod retention;
pub mod thumbnails;
pub mod writer;

pub use index::{
    CreateExportPlanParams, CreateSaveLastParams, DeletingSegment, ExportDbState, ExportMode,
    ExportOutcomeRecord, ExportRecord, GameRecord, NewSessionParams, NewThumbnailParams,
    PrepareSegmentParams, ReserveSegmentParams, SegmentDbState, SegmentRecord,
    SessionCleanupTarget, SessionDbState, SessionRecord, StoreError, StoreIndex, ThumbnailCursor,
    ThumbnailRecord, TimelineCursor, TimelinePage, TimelineSegmentEntry, MIGRATION_001_SQL,
};
pub use recovery::{recover_store, RecoveryOptions, RecoveryReport};
pub use retention::{
    FakeVolumeSpaceProvider, MaintenanceReport, MonotonicPlanRegistry, OsVolumeSpaceProvider,
    RetentionEngine, VolumeSpaceProvider, DEFAULT_PLAN_TTL_MS,
};
pub use thumbnails::{
    convert_bgra_to_bgr24, convert_bgra_to_rgb24, default_thumbnail_encoder,
    encode_bgra_to_jpeg_software, encode_bgra_to_jpeg_wic, generate_synthetic_bgra_frame,
    is_standard_thumbnail_size, persist_thumbnail_and_register, validate_bgra_buffer,
    validate_jpeg_markers, EncodedThumbnailResult, SoftwareJpegThumbnailEncoder, ThumbnailEncodeJob,
    ThumbnailEnqueueOutcome, ThumbnailError, ThumbnailJpegEncoder, ThumbnailStagingPool,
    ThumbnailWorker, ThumbnailWorkerMetrics, WicThumbnailEncoder,
    DEFAULT_SEGMENT_THUMBNAIL_INTERVAL_MS, DEFAULT_THUMBNAIL_JPEG_QUALITY,
    DEFAULT_THUMBNAIL_QUEUE_CAPACITY,
};
pub use writer::{
    remove_dir_if_empty, remove_file_with_retry, remove_tail_snapshot,
    write_thumbnail_atomic_unsynced, BufferOwnershipMarker, ManagedBufferRoot,
    PublishFragmentRequest, PublishedSegment, SaveLastTailSnapshotRequest, SegmentWriter,
    ThumbnailPayload, WrittenInit, WrittenTailSnapshot, BUFFER_SUBDIR, MAX_FRAGMENT_BYTES,
    MAX_TAIL_SNAPSHOT_BYTES, OWNERSHIP_MARKER_FILENAME, OWNERSHIP_MARKER_SCHEMA_VERSION,
};
