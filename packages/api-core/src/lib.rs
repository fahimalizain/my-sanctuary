//! Shared API types for the sanctuary Worker.
//!
//! Pure Rust — no `worker` dependency — so it can be unit-tested natively
//! (`cargo test -p api-core`) while still compiling for `wasm32-unknown-unknown`
//! inside `apps/worker`.

pub mod agenda;
pub mod agenda_fill;
pub mod api_key;
pub mod board;
pub mod calendar;
pub mod calendar_color;
pub use calendar::apply as calendar_apply;
pub use calendar::replica as calendar_replica;
pub use calendar::sync as calendar_sync;
pub use calendar::window as calendar_window;
pub mod categories;
pub mod consumption;
pub mod digest;
pub mod google_color;
pub mod lists;
pub mod mcp;
pub mod models;
pub mod oauth;
pub mod password;
pub mod pattern_gen;
pub mod realtime;
pub mod record;
pub mod repo;
pub mod routines;
pub mod rules;
pub mod standalone;
pub mod tasks;
pub mod time;
pub mod token;

mod config;
mod health;
mod session;

pub use agenda::{
    complete_occurrence, get_agenda, move_agenda_item, move_day_to_today, patch_occurrence,
    pause_occurrence, reopen_occurrence, reschedule_agenda_item, run_elongate_occurrences,
    skip_occurrence, start_occurrence, AgendaError, AgendaItemResponse, AgendaItemView,
    AgendaResponse, MoveDayToTodayResponse, OccurrenceActionResponse, OccurrenceResponse,
    OccurrenceView, AGENDA_KIND_OCCURRENCE, AGENDA_KIND_TASK, OCCURRENCE_STATUS_DONE,
    OCCURRENCE_STATUS_IN_PROGRESS, OCCURRENCE_STATUS_PENDING, OCCURRENCE_STATUS_SKIPPED,
};
pub use agenda_fill::{
    ensure_task_items, fill_occurrence_horizon, run_agenda_fill_cron, AgendaFillReport,
    MAX_LEAD_DAYS, OCCURRENCE_HORIZON_DAYS,
};
pub use board::{get_planned_board, PlannedBoardResponse, PlannedBoardRow};
pub use api_key::{
    create_api_key, expiry_instant_rfc3339, generate_api_key, hash_api_key, is_well_formed_api_key,
    list_api_keys, parse_authorization_header, revoke_api_key, should_touch_last_used,
    validate_api_key_name, validate_expires_on, ActiveKeyCountRow, ApiKey, ApiKeyError,
    ApiKeyOwner, ApiKeyOwnerRow, ApiKeyRepo, ApiKeyView, ApiKeysResponse, AuthorizationHeader,
    CreateApiKeyInput, CreateApiKeyResponse, DeleteApiKeyResponse, GeneratedApiKey, NewApiKey,
    API_KEY_AUTHENTICATE_SQL, API_KEY_COUNT_ACTIVE_SQL, API_KEY_DISPLAY_PREFIX_LEN,
    API_KEY_INSERT_SQL, API_KEY_LIST_BY_USER_ID_SQL, API_KEY_MARK_USED_SQL, API_KEY_PREFIX,
    API_KEY_SOFT_DELETE_SQL, LAST_USED_TOUCH_SECS, MAX_ACTIVE_API_KEYS, MAX_API_KEY_NAME_LEN,
};
pub use calendar::{
    classify_operator_warning, create_event, decide_webhook, delete_event, delete_event_for_user,
    ensure_calendar_event_labels, ensure_watch, is_public_https_callback, list_calendars,
    list_calendars_after_refresh_failure,
    list_events, list_events_after_refresh_failure, list_events_with_snapshot, load_list_snapshot,
    mint_run_id, operator_warning_record,
    parse_event_time_range, patch_event, patch_event_fields, persist_webhook_decision,
    renew_watch_if_needed, repair_inflight_operations, replica_due, request_calendar_repair,
    build_copy_payload, materialize_window, run_materialize_recurring_cron, should_materialize,
    MaterializeReport, MATERIALIZE_DAYS, MAX_MATERIALIZE_PER_TICK,
    run_fallback_cron, run_fallback_cron_with_clock, run_queue_sync, stop_watches_for_calendar,
    sync_calendar, sync_calendar_traced, tokens_match, update_event_for_user, CalendarError,
    CalendarEventsResponse, CalendarListOutput, ListSnapshot, CalendarRepairResponse, CalendarRepairStatus,
    CalendarSyncMessage, CalendarView, CalendarsResponse, CheckpointResult, CreateEventOutput,
    CreateEventResponse, CronReport, DeleteEventResponse, OperatorWarningLevel,
    OperatorWarningRecord, OperatorWarningThresholds, QueueSyncAction, QueueSyncReport,
    ReplicaApplyReport, ReplicaWalkDiagnostic, ReplicaWalkMeta, ReplicaWalkPhase,
    ReplicaWalkTrigger, SyncCalendarOutcome, SyncCalendarResult, StandaloneCalendarHttp,
    WebhookDecision,
    WebhookPersistResult, CALENDAR_REPAIR_COOLDOWN_SECS, CRON_MAX_REPLICA_CALENDARS,
    CRON_SYNC_STALE_SECS, GOOGLE_CALENDAR_LIST_URL, GOOGLE_CHANNELS_STOP_URL, GOOGLE_EVENTS_BASE_URL,
    SYNC_STALE_THRESHOLD_SECS, WATCH_DEFAULT_TTL_SECS, WATCH_RENEW_HORIZON_SECS,
};
pub use calendar_sync::{
    aggregate_sync_status, calendar_sync_view, classify_sync_error, classify_watch_coverage,
    events_sync_envelope, next_retry_rfc3339, next_retry_unix, refresh_watch_coverage,
    replica_query_fingerprint, replica_state_for_error, CalendarReplicaState, CalendarSyncView,
    EventCoverage, EventsSyncEnvelope, SyncAggregateStatus, SyncErrorCode, WatchCoverage,
    REPLICA_PROJECTION, SYNC_HEALTH_STALE_SECS,
};
pub use calendar_color::{
    calendar_fallback_color, color_for_event_title, paint_events, paint_events_default,
    load_paint_taxonomy, paint_events_for_user, paint_events_with_taxonomy,
    resolve_event_create_target, CalendarEventView, EventCreateTarget, PaintTaxonomy,
};
pub use config::{
    Config, ConfigError, OAuthConfig, DEFAULT_FRONTEND_URL, MIN_SESSION_SECRET_LEN,
};
pub use digest::{
    bed_minutes_past_noon, digest_days, digest_status, dirty_dates_for_span, dirty_dates_for_spans,
    distribute_event_durations, effective_zone_name, ensure_backfill_job, include_event,
    marker_kind, normalized_zone_name,
    resolve_sleep_category_id, run_digest_tick, run_digest_tick_user, shift_date,
    untracked_seconds, wake_minutes_past_midnight, BackfillJob, CategorySeconds, DayAnchors,
    DayDigest, DigestEvent, DigestEventRow, DigestJobKind, DigestQueueMessage, DigestRepo,
    DigestStatus, DigestTickReport, EventSpan, EventSpanRow, HourSeconds, JobStatus, MarkerKind,
    NightRow, ReclassifyRow, SleepMarker, SleepSource, WorkerQueueMessage, ALGO_VERSION,
    DEFAULT_SLEEP_SECS, DIGEST_TICK_BUDGET_DAYS, SLEEP_INTERRUPTION_MAX_SECS, SLEEP_PAIR_MAX_SECS,
    SYNTHETIC_SLEEP_CATEGORY_ID,
};
pub use google_color::{
    canonicalize_hex, is_event_label_hex, parse_hex_rgb, snap_to_event_label_hex,
    DEFAULT_EVENT_LABEL_COLOR, GOOGLE_EVENT_LABEL_COLORS, GOOGLE_EVENT_LABEL_NEUTRALS,
    HexColorError, NEUTRAL_CHROMA_THRESHOLD,
};
pub use health::{HealthResponse, VersionResponse};
pub use lists::{
    create_list, delete_list, list_lists, update_list, DeleteListResponse, ListsError,
    TaskListResponse, TaskListsResponse, SEED_LISTS,
};
pub use categories::{
    classify, create_category, delete_category, ensure_taxonomy, list_categories, slugify,
    update_category, CalendarScope, CategoriesError, CategoriesResponse, CategoryResponse,
    CategoryView, CategoryWithPatterns, ClassifyOutcome, DeleteCategoryResponse, MAX_PATTERN_LEN,
};
pub use consumption::{
    assemble_consumption, consumption_report, ConsumptionGroupTotal, ConsumptionReport,
    ConsumptionRow,
};
pub use oauth::{
    authorization_url, exchange_and_login, generate_state, HttpClient, HttpError, OAuthError,
    GOOGLE_AUTH_URL, GOOGLE_TOKEN_URL, GOOGLE_USERINFO_URL, OAUTH_SCOPES,
};
pub use pattern_gen::{
    emit_affixes, extract_hole, fill_regex, split_hole, ExtractError, FillError, HoleSplit,
};
pub use password::{
    hash_password, hash_password_with_iterations, verify_password, PasswordError,
    MAX_PASSWORD_ITERATIONS, MIN_PASSWORD_ITERATIONS, PASSWORD_ALGORITHM, PASSWORD_ITERATIONS,
    PASSWORD_KEY_LEN, PASSWORD_SALT_LEN,
};
pub use realtime::{RealtimeKind, RealtimeMessage, RealtimeNotify};
pub use record::{
    assemble_record, record_report, EstimatedNight, HeatmapRow, RankingRow, RecordCategoryRow,
    RecordCategorySecondsRow, RecordData, RecordDay, RecordDaySecondsRow, RecordError,
    RecordHourSecondsRow, RecordMetaRow, RecordNightRow, RecordQuality, RecordRange, RecordReport,
    RecordRepo, RecordSegment, RecordTitleCandidateRow, RecordWindow, TrendPoint, UnclassifiedTitle,
    YearRow, ESTIMATED_NIGHTS_CAP, RECORD_CATEGORIES_SQL, RECORD_CATEGORY_SECONDS_SQL,
    RECORD_EARLIEST_META_DATE_SQL, RECORD_EARLIEST_NIGHT_DATE_SQL, RECORD_HOUR_SECONDS_SQL,
    RECORD_META_SQL, RECORD_NIGHTS_SQL, RECORD_PRIMARY_TIME_ZONE_SQL,
    RECORD_PRODUCTIVE_SECONDS_SQL, RECORD_UNCLASSIFIED_TITLES_SQL, TREND_WINDOW_DAYS,
    UNCLASSIFIED_TITLES_CAP, YEARS_CAP,
};
pub use routines::{
    create_routine, delete_routine, list_routines, occurrence_dates, reorder_routines,
    update_routine, validate_recurrence, DeleteRoutineResponse, ReorderRoutinesInput,
    RoutineResponse, RoutinesError, RoutinesResponse, RoutineView, DEFAULT_ESTIMATED_MINUTES,
    MIN_ESTIMATED_MINUTES,
};
pub use rules::{
    archive_rules, create_global_pause, create_rule, delete_pause, digest_load_floor,
    ensure_default_rules, list_pauses, pause_rule, reorder_rules, resume_rule, rule_phase,
    score_board, score_rule, scoreboard, seed_rule_id, set_rule_archived, today, update_rule,
    window_start, ArchiveResponse, BoardInput, CategoryCatalog, DigestFlags, DigestSlice,
    NewPauseInput, NewRuleInput, NewRuleRow, NotFull, PausePeriod, PauseResponse, PauseRow,
    PauseRuleInput, PauseView, PausesResponse, ReorderInput, Revision, RevisionRow, RuleKind,
    RuleParams, RulePhase, RuleRepo, RuleRow, RuleScore, RuleSpec, RuleStatus, RulesError,
    Scoreboard, SeedOutcome, UpdateRuleInput, HISTORY_BUILDING, MAX_TARGET_HOURS,
    MAX_TARGET_MINUTES, SEED_HISTORY_DAYS,
};
pub use standalone::{
    ensure_standalone_calendar, login, normalize_username, register, standalone_calendar_local_id,
    standalone_google_calendar_id, LoginInput, RegisterInput, StandaloneAuthConfig,
    StandaloneAuthError, FALLBACK_TIME_ZONE, MAX_NAME_LEN, MAX_PASSWORD_LEN, MAX_USERNAME_LEN,
    MIN_PASSWORD_LEN, MIN_USERNAME_LEN, STANDALONE_CALENDAR_SUMMARY,
};
pub use repo::{
    build_event_upsert_if_owner_sql, build_event_upsert_sql, build_occurrence_delete_by_ids_sql,
    build_occurrence_insert_sql, build_occurrence_list_by_ids_sql, build_replica_seen_insert_sql,
    chunk_events_for_upsert,
    build_agenda_item_delete_by_refs_sql, build_agenda_item_insert_sql,
    build_agenda_item_list_by_refs_sql, build_routine_list_by_ids_sql,
    AgendaItemRepo,
    CalendarEventOperationRepo, CalendarEventRepo, CalendarRepo, LocalCredentialRepo, OccurrenceRepo, RepoError,
    RoutineRepo, TaskCategoryRepo,
    TaskListRepo, TaskLogRepo, TaskRepo, TokenRepo, UserRepo, WatchChannelRepo,
    AGENDA_ITEM_DELETE_BY_REF_SQL, AGENDA_ITEM_DELETE_BY_REFS_CHUNK_SIZE,
    AGENDA_ITEM_DELETE_SQL, AGENDA_ITEM_GET_BY_ID_SQL,
    AGENDA_ITEM_GET_BY_KEY_SQL, AGENDA_ITEM_GET_BY_REF_SQL, AGENDA_ITEM_INSERT_SQL,
    AGENDA_ITEM_INSERT_CHUNK_SIZE, AGENDA_ITEM_INSERT_COL_COUNT,
    AGENDA_ITEM_LIST_BY_USER_AND_DATE_SQL,
    AGENDA_ITEM_LIST_BY_USER_AND_DATE_RANGE_SQL,
    AGENDA_ITEM_LIST_BY_REFS_CHUNK_SIZE, AGENDA_ITEM_MAX_SORT_ORDER_SQL,
    AGENDA_ITEM_MIN_LOCAL_DATE_SQL, AGENDA_ITEM_OLDEST_PENDING_LOCAL_DATE_BEFORE_SQL,
    AGENDA_ITEM_SET_LOCAL_DATE_SQL, AGENDA_ITEM_SET_SORT_ORDER_SQL,
    AGENDA_ITEM_SHIFT_SORT_ORDER_SQL,
    CALENDAR_BUMP_DIRTY_REQUESTED_SQL, CALENDAR_CLEAR_AUTHORIZATION_REQUIRED_SQL,
    CALENDAR_GET_BY_ID_UNFILTERED_SQL,
    CALENDAR_INSERT_STANDALONE_SQL,
    CALENDAR_LIST_STATE_GET_SQL,
    CALENDAR_LIST_STATE_UPSERT_SQL, CALENDAR_LIST_SYNC_ENABLED_SQL,
    CALENDAR_LIST_USER_IDS_SQL,
    CALENDAR_MARK_DIRTY_APPLIED_SQL,
    CALENDAR_BEGIN_REPLICA_RESEED_SQL, CALENDAR_RECORD_SYNC_ATTEMPT_SQL,
    CALENDAR_RECORD_SYNC_CONTENTION_SQL, CALENDAR_RECORD_SYNC_FAILURE_SQL,
    CALENDAR_RECORD_SYNC_SUCCESS_IF_OWNER_SQL,
    CALENDAR_RECORD_SYNC_SUCCESS_SQL, CALENDAR_RELEASE_LEASE_SQL, CALENDAR_RENEW_LEASE_SQL,
    CALENDAR_SET_EVENT_LABELS_SQL, CALENDAR_SET_WATCH_COVERAGE_SQL, CALENDAR_TRY_ACQUIRE_LEASE_SQL,
    CALENDAR_LEASE_HELD_SQL, EVENT_CLEAR_REPLICA_SEEN_FOR_CALENDAR_SQL,
    EVENT_DELETE_BY_GOOGLE_EVENT_ID_IF_OWNER_SQL, EVENT_GET_BY_CALENDAR_AND_GOOGLE_ID_SQL,
    EVENT_GET_ID_BY_NATURAL_KEY_SQL, EVENT_SWEEP_ABSENT_IF_OWNER_SQL,
    EVENT_SWEEP_ABSENT_SPANS_IF_OWNER_SQL, EVENT_UPSERT_CHUNK_SIZE,
    EVENT_UPSERT_COL_COUNT, REPLICA_SEEN_INSERT_CHUNK_SIZE, REPLICA_SEEN_INSERT_COL_COUNT,
    OCCURRENCE_GET_BY_ID_SQL, OCCURRENCE_GET_BY_ROUTINE_AND_DATE_SQL, OCCURRENCE_INSERT_SQL,
    OCCURRENCE_INSERT_CHUNK_SIZE, OCCURRENCE_INSERT_COL_COUNT,
    OCCURRENCE_LIST_BY_IDS_CHUNK_SIZE, OCCURRENCE_LIST_BY_USER_AND_DATE_SQL,
    OCCURRENCE_LIST_BY_USER_AND_DATE_RANGE_SQL,
    OCCURRENCE_LIST_IN_PROGRESS_SQL, OCCURRENCE_CLEAR_EVENT_IDS_SQL, OCCURRENCE_SET_EVENT_IDS_SQL,
    OCCURRENCE_SET_STATUS_SQL, OCCURRENCE_UPDATE_TITLE_SQL,
    ROUTINE_DELETE_SQL, ROUTINE_GET_BY_ID_SQL, ROUTINE_INSERT_SQL,
    ROUTINE_LIST_BY_IDS_CHUNK_SIZE, ROUTINE_LIST_BY_USER_ID_SQL,
    ROUTINE_LIST_USER_IDS_WITH_LIVING_SQL, ROUTINE_MAX_SORT_ORDER_SQL,
    ROUTINE_SET_SORT_ORDER_SQL, ROUTINE_UPDATE_SQL,
    TASK_CATEGORY_COUNT_BY_USER_ID_SQL, TASK_CATEGORY_COUNT_CHILDREN_SQL,
    TASK_CATEGORY_DELETE_SQL, TASK_CATEGORY_GET_BY_ID_SQL, TASK_CATEGORY_GET_UNTRACKED_SQL,
    TASK_CATEGORY_INSERT_SQL, TASK_CATEGORY_LIST_BY_USER_ID_SQL,
    TASK_CATEGORY_PATTERNS_DELETE_SQL, TASK_CATEGORY_PATTERNS_INSERT_SQL,
    TASK_CATEGORY_PATTERNS_LIST_SQL, TASK_CATEGORY_UPDATE_SQL, TASK_DELETE_SQL,
    TASK_GET_BY_ID_SQL, TASK_INSERT_SQL, TASK_LIST_BY_USER_ID_SQL, TASK_LIST_COUNT_BY_USER_ID_SQL,
    TASK_LIST_COUNT_ROOT_CATEGORIES_SQL, TASK_LIST_DELETE_SQL, TASK_LIST_GET_BY_ID_SQL,
    TASK_LIST_INSERT_SQL, TASK_LIST_LIST_BY_USER_ID_SQL, TASK_LIST_UPDATE_SQL,
    TASK_LIST_USER_IDS_WITH_OPEN_SQL,
    TASK_MAX_SORT_ORDER_SQL, TASK_SET_SORT_ORDER_SQL, TASK_SHIFT_SORT_ORDER_RANGE_SQL,
    TASK_SHIFT_SORT_ORDER_SQL, TASK_UPDATE_SQL, TASK_LIST_IN_PROGRESS_SQL,
    TASK_LOG_LATEST_STARTED_BY_TASK_ID_SQL, USER_SET_FOCUSED_TASK_ID_SQL,
    LOCAL_CREDENTIAL_GET_BY_USERNAME_SQL, LOCAL_CREDENTIAL_INSERT_SQL,
    LOCAL_CREDENTIAL_UPDATE_PASSWORD_SQL, USER_INSERT_STANDALONE_SQL,
    standalone_event_labels_json,
    WATCH_CHANNEL_LIST_ALL_SQL, WATCH_CHANNEL_LIST_BY_USER_ID_SQL,
};
pub use tasks::{
    classify_title, complete_task, create_task, delete_task, delete_focus, discard_task,
    focus_task, list_tasks, load_tasks_snapshot, move_task, pause_task, run_elongate_cron, start_task, stop_task,
    update_task, TasksSnapshot, ClassifyResponse, DeleteTaskResponse, ElongateReport, FocusTaskResponse,
    MoveTaskInput, MoveTaskResponse, TaskActionResponse, TaskAgenda, TaskAgendaView,
    TaskCategorySummary, TaskResponse, TasksError, TasksResponse, TaskView,
    DEFAULT_DURATION_MINUTES, MIN_DURATION_MINUTES,
    START_EVENT_MINUTES, TASK_LOG_COMPLETED, TASK_LOG_DISCARDED, TASK_LOG_FOCUSED,
    TASK_LOG_HANDED_OFF, TASK_LOG_PAUSED, TASK_LOG_PLANNED, TASK_LOG_REOPENED, TASK_LOG_STARTED,
    TASK_LOG_STOPPED, TASK_LOG_UNFOCUSED, TASK_LOG_UNPLANNED, TASK_STATUS_COMPLETED,
    TASK_STATUS_DISCARDED, TASK_STATUS_IN_PROGRESS, TASK_STATUS_OPEN, TASK_STATUS_PLANNED,
    TASK_STATUS_WAITING,
};
pub use session::{
    clear_session_cookie_header, cookie_value_from_header, seal, session_cookie_header, unseal,
    LogoutResponse, MeResponse, SessionError, SessionUser, SESSION_COOKIE_NAME,
    SESSION_DURATION_SECS,
};
pub use time::{
    ceil_5min_unix_in_zone, civil_date_in_zone, nearest_minute_unix, parse_iana_tz,
    rfc3339_to_unix_secs, unix_secs_to_rfc3339, CellClock, Clock, FrozenClock,
};
pub use token::{
    classify_refresh_failure, is_refresh_auth_revoked, refresh_if_needed, GoogleAccess,
    RefreshFailureKind, TokenError, REFRESH_SKEW_SECS,
};
