use anyhow::{anyhow, Result};
use chrono::{DateTime, Local, NaiveDate, Utc};
use csv::Writer;
use log::{debug, error, info, warn};
use rusqlite::{params, Connection, OptionalExtension};
use rusqlite_migration::{Error as MigrationError, MigrationDefinitionError, Migrations, M};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::fs;
use std::path::PathBuf;
use tauri::AppHandle;
use tauri_specta::Event;

/// Database migrations for transcription history.
/// Each migration is applied in order. The library tracks which migrations
/// have been applied using SQLite's user_version pragma.
///
/// Note: For users upgrading from tauri-plugin-sql, migrate_from_tauri_plugin_sql()
/// converts the old _sqlx_migrations table tracking to the user_version pragma,
/// ensuring migrations don't re-run on existing databases.
static MIGRATIONS: &[M] = &[
    M::up(
        "CREATE TABLE IF NOT EXISTS transcription_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            file_name TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            saved BOOLEAN NOT NULL DEFAULT 0,
            title TEXT NOT NULL,
            transcription_text TEXT NOT NULL
        );",
    ),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_processed_text TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_process_prompt TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_process_requested BOOLEAN NOT NULL DEFAULT 0;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN model_id TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN routed BOOLEAN NOT NULL DEFAULT 0;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN routing_result TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN tags TEXT;"),
    // Quality and metadata for data tagging
    M::up("ALTER TABLE transcription_history ADD COLUMN ground_truth TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN quality TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN speech_speed TEXT;"),
    // Experiment system: track transcription accuracy tests (for programmatic use)
    M::up(
        "CREATE TABLE IF NOT EXISTS experiment_groups (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            recording_id INTEGER NOT NULL,
            original_transcript TEXT NOT NULL,
            ground_truth TEXT,
            speech_speed TEXT DEFAULT 'normal',
            recording_quality TEXT DEFAULT 'good',
            created_at INTEGER NOT NULL,
            is_complete BOOLEAN NOT NULL DEFAULT 0,
            notes TEXT,
            FOREIGN KEY (recording_id) REFERENCES transcription_history(id)
        );",
    ),
    M::up(
        "CREATE TABLE IF NOT EXISTS transcription_variants (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            experiment_group_id INTEGER NOT NULL,
            model_id TEXT NOT NULL,
            parameters TEXT NOT NULL,
            transcription_text TEXT NOT NULL,
            match_score REAL,
            ranking INTEGER,
            is_acceptable BOOLEAN NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            notes TEXT,
            FOREIGN KEY (experiment_group_id) REFERENCES experiment_groups(id)
        );",
    ),
    // Migration 12: Add file_name_vad column for VAD-filtered recording reference.
    // The main file_name now stores the raw (unfiltered) recording.
    M::up("ALTER TABLE transcription_history ADD COLUMN file_name_vad TEXT;"),
    // Migration 13: Add delivered_text column — the final text as actually pasted,
    // including spliced voice-insert tokens (NULL when no tokens were spliced).
    M::up("ALTER TABLE transcription_history ADD COLUMN delivered_text TEXT;"),
];

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct ExperimentGroup {
    pub id: i64,
    pub recording_id: i64,
    pub original_transcript: String,
    pub ground_truth: Option<String>,
    pub speech_speed: String,
    pub recording_quality: String,
    pub created_at: i64,
    pub is_complete: bool,
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct TranscriptionVariant {
    pub id: i64,
    pub experiment_group_id: i64,
    pub model_id: String,
    pub parameters: String,
    pub transcription_text: String,
    pub match_score: Option<f32>,
    pub ranking: Option<i32>,
    pub is_acceptable: bool,
    pub created_at: i64,
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct PaginatedHistory {
    pub entries: Vec<HistoryEntry>,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
#[serde(tag = "action")]
pub enum HistoryUpdate {
    #[serde(rename = "added")]
    Added { entry: HistoryEntry },
    #[serde(rename = "updated")]
    Updated { entry: HistoryEntry },
    #[serde(rename = "deleted")]
    Deleted { id: i64 },
    #[serde(rename = "toggled")]
    Toggled { id: i64 },
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct HistoryEntry {
    pub id: i64,
    pub file_name: String,
    pub timestamp: i64,
    pub saved: bool,
    pub title: String,
    pub transcription_text: String,
    /// Final text as actually pasted, including spliced voice-insert tokens;
    /// set only when tokens were spliced.
    pub delivered_text: Option<String>,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
    pub post_process_requested: bool,
    pub model_id: Option<String>,
    pub routed: bool,
    /// JSON string of routing handler results, e.g.
    /// `[{"status":"✅","handler":"Daily","classification":"diary_entry","file_path":null}]`.
    /// Set after the boss_router subprocess completes.
    pub routing_result: Option<String>,
    /// JSON array of tags for categorizing recordings, e.g. `["fast", "slow", "test"]`.
    /// Used for research and experimentation purposes.
    pub tags: Option<String>,
    /// Ground truth text - what the user actually said (corrected transcription).
    /// Used for transcription accuracy experiments.
    pub ground_truth: Option<String>,
    /// Quality rating: "good", "okay", "bad".
    /// User's assessment of recording quality.
    pub quality: Option<String>,
    /// Speech speed: "fast", "normal", "slow".
    /// User's assessment of speech speed.
    pub speech_speed: Option<String>,
    /// File name of the VAD-filtered WAV recording (for debugging VAD quality).
    /// The main `file_name` field now stores the raw (unfiltered) recording.
    pub file_name_vad: Option<String>,
    /// The name of the file this entry was transcribed from; `None` for a
    /// dictation. Set by the file-transcription jobs (upstream 73c09585);
    /// such entries never age out of retention and never count as the "last
    /// transcript".
    pub source_name: Option<String>,
}

pub struct HistoryManager {
    app_handle: AppHandle,
    recordings_dir: PathBuf,
    db_path: PathBuf,
}

impl HistoryManager {
    pub fn new(app_handle: &AppHandle) -> Result<Self> {
        // Create recordings directory in app data dir
        let app_data_dir = crate::portable::app_data_dir(app_handle)?;
        let recordings_dir = app_data_dir.join("recordings");
        let db_path = app_data_dir.join("history.db");

        // Ensure recordings directory exists
        if !recordings_dir.exists() {
            fs::create_dir_all(&recordings_dir)?;
            debug!("Created recordings directory: {:?}", recordings_dir);
        }

        let manager = Self {
            app_handle: app_handle.clone(),
            recordings_dir,
            db_path,
        };

        // Initialize database and run migrations synchronously
        manager.init_database()?;

        // Clean up orphaned temp files from crashed atomic writes
        manager.cleanup_orphaned_temp_files();

        Ok(manager)
    }

    fn init_database(&self) -> Result<()> {
        info!("Initializing database at {:?}", self.db_path);

        let mut conn = Connection::open(&self.db_path)?;

        // Handle migration from tauri-plugin-sql to rusqlite_migration
        // tauri-plugin-sql used _sqlx_migrations table, rusqlite_migration uses user_version pragma
        self.migrate_from_tauri_plugin_sql(&conn)?;

        // Create migrations object and run to latest version
        let migrations = Migrations::new(MIGRATIONS.to_vec());

        // Validate migrations in debug builds
        #[cfg(debug_assertions)]
        migrations.validate().expect("Invalid migrations");

        // Get current version before migration
        let version_before: i32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        debug!("Database version before migration: {}", version_before);

        // Apply any pending migrations. If the database was previously migrated by a build
        // that defined more migrations than the current binary (e.g., an experimental branch was
        // rolled back), rusqlite_migration returns DatabaseTooFarAhead. As long as the actual
        // schema already contains all expected columns, we can safely clamp user_version back to
        // the latest migration defined by the current code instead of crashing on startup.
        if let Err(e) = migrations.to_latest(&mut conn) {
            if let MigrationError::MigrationDefinition(
                MigrationDefinitionError::DatabaseTooFarAhead,
            ) = e
            {
                warn!(
                    "Database user_version ({}) is ahead of the current migrations ({}). \
                     This can happen after running an experimental build with extra migrations. \
                     Verifying schema and clamping user_version if safe.",
                    version_before,
                    MIGRATIONS.len()
                );
                self.verify_and_fix_schema(&conn)?;
                conn.pragma_update(None, "user_version", MIGRATIONS.len() as i32)?;
                info!(
                    "Database user_version clamped from {} to {}. Startup continuing.",
                    version_before,
                    MIGRATIONS.len()
                );
            } else {
                return Err(e.into());
            }
        }

        // Get version after migration
        let version_after: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

        if version_after > version_before {
            info!(
                "Database migrated from version {} to {}",
                version_before, version_after
            );
        } else {
            debug!("Database already at latest version {}", version_after);
        }

        // Defensive schema verification: ensure all expected columns exist
        // This handles edge cases where user_version is correct but columns are missing
        // (e.g., from failed migrations that were manually patched)
        self.verify_and_fix_schema(&conn)?;

        // Not a migration: a higher user_version makes released builds refuse
        // the database, while an extra nullable column is invisible to them
        // (upstream 73c09585, "keep history.db openable by older and newer
        // versions").
        Self::ensure_source_name_column(&conn)?;

        Ok(())
    }

    /// Whether `transcription_history` has a column with that name.
    fn has_column(conn: &Connection, name: &str) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('transcription_history') WHERE name = ?1",
            [name],
            |row| row.get(0),
        )?)
    }

    /// Adds the `source_name` column if it is missing, without touching
    /// `user_version`. Idempotent; older and newer builds can still open the
    /// database either way.
    fn ensure_source_name_column(conn: &Connection) -> Result<()> {
        if !Self::has_column(conn, "source_name")? {
            conn.execute(
                "ALTER TABLE transcription_history ADD COLUMN source_name TEXT",
                [],
            )?;
            info!("Added the source_name column to transcription history");
        }
        Ok(())
    }

    /// Clean up orphaned temporary files left by crashed atomic WAV writes.
    /// These files have the `.tmp` suffix and are normally renamed to `.wav`
    /// after successful writes. If the process crashes mid-write, they remain
    /// in the recordings directory.
    fn cleanup_orphaned_temp_files(&self) {
        let entries = match fs::read_dir(&self.recordings_dir) {
            Ok(entries) => entries,
            Err(e) => {
                warn!(
                    "Failed to read recordings directory for temp file cleanup: {}",
                    e
                );
                return;
            }
        };

        let mut cleaned = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.ends_with(".wav.tmp") {
                    match fs::remove_file(&path) {
                        Ok(()) => {
                            debug!("Cleaned up orphaned temp file: {:?}", path);
                            cleaned += 1;
                        }
                        Err(e) => {
                            warn!("Failed to remove orphaned temp file {:?}: {}", path, e);
                        }
                    }
                }
            }
        }

        if cleaned > 0 {
            info!(
                "Cleaned up {} orphaned temp file(s) from recordings directory",
                cleaned
            );
        }
    }

    /// Migrate from tauri-plugin-sql's migration tracking to rusqlite_migration's.
    /// tauri-plugin-sql used a _sqlx_migrations table, while rusqlite_migration uses
    /// SQLite's user_version pragma. This function checks if the old system was in use
    /// and sets the user_version accordingly so migrations don't re-run.
    fn migrate_from_tauri_plugin_sql(&self, conn: &Connection) -> Result<()> {
        // Check if the old _sqlx_migrations table exists
        let has_sqlx_migrations: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);

        if !has_sqlx_migrations {
            return Ok(());
        }

        // Check current user_version
        let current_version: i32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

        if current_version > 0 {
            // Already migrated to rusqlite_migration system
            return Ok(());
        }

        // Get the highest version from the old migrations table
        let old_version: i32 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations WHERE success = 1",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if old_version > 0 {
            info!(
                "Migrating from tauri-plugin-sql (version {}) to rusqlite_migration",
                old_version
            );

            // Set user_version to match the old migration state
            conn.pragma_update(None, "user_version", old_version)?;

            // Optionally drop the old migrations table (keeping it doesn't hurt)
            // conn.execute("DROP TABLE IF EXISTS _sqlx_migrations", [])?;

            info!(
                "Migration tracking converted: user_version set to {}",
                old_version
            );
        }

        Ok(())
    }

    /// Verify database schema integrity and fix missing columns.
    /// This handles edge cases where user_version is correct but columns are missing
    /// (e.g., from failed migrations or manual database edits).
    fn verify_and_fix_schema(&self, conn: &Connection) -> Result<()> {
        // Expected columns for transcription_history (migrations 1-11)
        let expected_columns = [
            "id",
            "file_name",
            "timestamp",
            "saved",
            "title",
            "transcription_text",
            "post_processed_text",
            "post_process_prompt",
            "post_process_requested",
            "model_id",
            "routed",
            "routing_result",
            "tags",
            "ground_truth",
            "quality",
            "speech_speed",
            "file_name_vad",
            "delivered_text",
        ];

        // Get actual columns from the database
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('transcription_history') ORDER BY cid")?;
        let actual_columns: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        // Find missing columns
        let missing_columns: Vec<&str> = expected_columns
            .iter()
            .filter(|col| !actual_columns.contains(&col.to_string()))
            .copied()
            .collect();

        if missing_columns.is_empty() {
            debug!("Schema verification passed - all columns present");
            return Ok(());
        }

        // Log warning about schema inconsistency
        warn!(
            "Schema inconsistency detected: missing columns {:?}. User may have encountered \
             a partial migration. Attempting to fix...",
            missing_columns
        );

        // Add missing columns
        for column in missing_columns {
            let column_def = match column {
                "ground_truth" => "ground_truth TEXT",
                "quality" => "quality TEXT",
                "speech_speed" => "speech_speed TEXT",
                // These columns should have been created by migrations, but if somehow missing,
                // add them with safe defaults
                "post_processed_text" => "post_processed_text TEXT",
                "post_process_prompt" => "post_process_prompt TEXT",
                "post_process_requested" => "post_process_requested BOOLEAN NOT NULL DEFAULT 0",
                "model_id" => "model_id TEXT",
                "routed" => "routed BOOLEAN NOT NULL DEFAULT 0",
                "routing_result" => "routing_result TEXT",
                "tags" => "tags TEXT",
                "file_name_vad" => "file_name_vad TEXT",
                "delivered_text" => "delivered_text TEXT",
                // Base columns should never be missing (table creation), but handle gracefully
                _ => {
                    warn!("Unexpected missing column '{}', skipping", column);
                    continue;
                }
            };

            info!(
                "Adding missing column '{}' to transcription_history",
                column
            );
            conn.execute(
                &format!(
                    "ALTER TABLE transcription_history ADD COLUMN {}",
                    column_def
                ),
                [],
            )?;
        }

        info!("Schema verification completed - all columns now present");
        Ok(())
    }

    fn get_connection(&self) -> Result<Connection> {
        Ok(Connection::open(&self.db_path)?)
    }

    fn map_history_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
        Ok(HistoryEntry {
            id: row.get("id")?,
            file_name: row.get("file_name")?,
            timestamp: row.get("timestamp")?,
            saved: row.get("saved")?,
            title: row.get("title")?,
            transcription_text: row.get("transcription_text")?,
            delivered_text: row.get("delivered_text").unwrap_or(None),
            // Handle optional columns that may not exist in older databases
            post_processed_text: row.get("post_processed_text").unwrap_or(None),
            post_process_prompt: row.get("post_process_prompt").unwrap_or(None),
            post_process_requested: row.get("post_process_requested").unwrap_or(false),
            model_id: row.get("model_id").unwrap_or(None),
            routed: row.get("routed").unwrap_or(false),
            routing_result: row.get("routing_result").unwrap_or(None),
            tags: row.get("tags").unwrap_or(None),
            ground_truth: row.get("ground_truth").unwrap_or(None),
            quality: row.get("quality").unwrap_or(None),
            speech_speed: row.get("speech_speed").unwrap_or(None),
            file_name_vad: row.get("file_name_vad").unwrap_or(None),
            // Optional column added without a migration (keeps user_version
            // low so older builds can still open the database); queries that
            // don't select it read as `None`.
            source_name: row.get("source_name").unwrap_or(None),
        })
    }

    pub fn recordings_dir(&self) -> &std::path::Path {
        &self.recordings_dir
    }

    /// Save a new history entry to the database.
    /// The WAV file should already have been written to the recordings directory.
    pub fn save_entry(
        &self,
        file_name: String,
        transcription_text: String,
        post_process_requested: bool,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
        model_id: Option<String>,
        routed: bool,
        delivered_text: Option<String>,
    ) -> Result<HistoryEntry> {
        self.save_entry_with_vad(
            file_name,
            transcription_text,
            post_process_requested,
            post_processed_text,
            post_process_prompt,
            model_id,
            routed,
            None,
            delivered_text,
        )
    }

    /// Save a new history entry with an optional VAD-filtered WAV file reference.
    pub fn save_entry_with_vad(
        &self,
        file_name: String,
        transcription_text: String,
        post_process_requested: bool,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
        model_id: Option<String>,
        routed: bool,
        file_name_vad: Option<String>,
        delivered_text: Option<String>,
    ) -> Result<HistoryEntry> {
        let timestamp = Utc::now().timestamp();
        let title = self.format_timestamp_title(timestamp);

        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO transcription_history (
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                delivered_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                model_id,
                routed,
                file_name_vad
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                &file_name,
                timestamp,
                false,
                &title,
                &transcription_text,
                &delivered_text,
                &post_processed_text,
                &post_process_prompt,
                post_process_requested,
                &model_id,
                routed,
                &file_name_vad,
            ],
        )?;

        let entry = HistoryEntry {
            id: conn.last_insert_rowid(),
            file_name,
            timestamp,
            saved: false,
            title,
            transcription_text,
            delivered_text,
            post_processed_text,
            post_process_prompt,
            post_process_requested,
            model_id,
            routed,
            routing_result: None,
            tags: None,
            ground_truth: None,
            quality: None,
            speech_speed: None,
            file_name_vad,
            source_name: None,
        };

        debug!("Saved history entry with id {}", entry.id);

        self.cleanup_old_entries()?;

        // Emit typed event for real-time frontend updates
        if let Err(e) = (HistoryUpdate::Added {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    /// Save the entry for a file whose audio is already at `file_name` (the
    /// recording is written before this call, so a quit never leaves an
    /// entry without audio). Its transcription is queued separately by the
    /// jobs manager. Retention never removes it (only deleting it does);
    /// never post-processed. Upstream 73c09585.
    pub fn save_file_entry(&self, file_name: String, source_name: String) -> Result<HistoryEntry> {
        let timestamp = Utc::now().timestamp();
        let title = self.format_timestamp_title(timestamp);

        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO transcription_history (
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                post_process_requested,
                source_name
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &file_name,
                timestamp,
                false,
                &title,
                String::new(),
                false,
                &source_name,
            ],
        )?;

        let entry = HistoryEntry {
            id: conn.last_insert_rowid(),
            file_name,
            timestamp,
            saved: false,
            title,
            transcription_text: String::new(),
            delivered_text: None,
            post_processed_text: None,
            post_process_prompt: None,
            post_process_requested: false,
            model_id: None,
            routed: false,
            routing_result: None,
            tags: None,
            ground_truth: None,
            quality: None,
            speech_speed: None,
            file_name_vad: None,
            source_name: Some(source_name),
        };

        debug!("Saved file history entry with id {}", entry.id);

        // Emit typed event for real-time frontend updates
        if let Err(e) = (HistoryUpdate::Added {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    /// Update an existing history entry with new transcription results (used by retry).
    pub fn update_transcription(
        &self,
        id: i64,
        transcription_text: String,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
        model_id: Option<String>,
    ) -> Result<HistoryEntry> {
        let conn = self.get_connection()?;
        let entry = Self::update_transcription_with_conn(
            &conn,
            id,
            transcription_text,
            post_processed_text,
            post_process_prompt,
            model_id,
        )?;

        debug!("Updated transcription for history entry {}", id);

        if let Err(e) = (HistoryUpdate::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    /// UPDATE + re-select shared by `update_transcription` and the tests.
    /// A retranscription replaces the spoken text, so any delivered text from
    /// the previous paste (spliced voice-insert tokens) is stale — cleared to NULL.
    fn update_transcription_with_conn(
        conn: &Connection,
        id: i64,
        transcription_text: String,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
        model_id: Option<String>,
    ) -> Result<HistoryEntry> {
        let updated = conn.execute(
            "UPDATE transcription_history
             SET transcription_text = ?1,
                 post_processed_text = ?2,
                 post_process_prompt = ?3,
                 model_id = ?4,
                 delivered_text = NULL
             WHERE id = ?5",
            params![
                transcription_text,
                post_processed_text,
                post_process_prompt,
                model_id,
                id
            ],
        )?;

        if updated == 0 {
            return Err(anyhow!("History entry {} not found", id));
        }

        let entry = conn
            .query_row(
                "SELECT id, file_name, timestamp, saved, title, transcription_text, delivered_text, post_processed_text, post_process_prompt, post_process_requested, model_id, routed, routing_result, file_name_vad
                 FROM transcription_history WHERE id = ?1",
                params![id],
                Self::map_history_entry,
            )?;

        Ok(entry)
    }

    /// Save routing results to an existing history entry (called after boss_router subprocess).
    pub fn update_routing_result(
        &self,
        id: i64,
        routing_result: Option<String>,
    ) -> Result<HistoryEntry> {
        let conn = self.get_connection()?;
        let updated = conn.execute(
            "UPDATE transcription_history
             SET routing_result = ?1
             WHERE id = ?2",
            params![routing_result, id],
        )?;

        if updated == 0 {
            return Err(anyhow!("History entry {id} not found for routing update."));
        }

        let entry = conn
            .query_row(
                "SELECT id, file_name, timestamp, saved, title, transcription_text, delivered_text, post_processed_text, post_process_prompt, post_process_requested, model_id, routed, routing_result, tags, ground_truth, quality, speech_speed, file_name_vad
                 FROM transcription_history WHERE id = ?1",
                params![id],
                Self::map_history_entry,
            )?;

        debug!("Updated routing result for history entry {}", id);

        if let Err(e) = (HistoryUpdate::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    /// Set the delivered text (final text as actually pasted, including spliced
    /// voice-insert tokens) for an existing history entry.
    /// Used by paths that paste before they can compute the delivered text,
    /// e.g. the router no-router fallback.
    pub fn update_delivered_text(
        &self,
        id: i64,
        delivered_text: Option<String>,
    ) -> Result<HistoryEntry> {
        let conn = self.get_connection()?;
        let updated = conn.execute(
            "UPDATE transcription_history
             SET delivered_text = ?1
             WHERE id = ?2",
            params![delivered_text, id],
        )?;

        if updated == 0 {
            return Err(anyhow!(
                "History entry {id} not found for delivered text update."
            ));
        }

        let entry = conn
            .query_row(
                "SELECT id, file_name, timestamp, saved, title, transcription_text, delivered_text, post_processed_text, post_process_prompt, post_process_requested, model_id, routed, routing_result, tags, ground_truth, quality, speech_speed, file_name_vad
                 FROM transcription_history WHERE id = ?1",
                params![id],
                Self::map_history_entry,
            )?;

        debug!("Updated delivered text for history entry {}", id);

        if let Err(e) = (HistoryUpdate::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    pub fn cleanup_old_entries(&self) -> Result<()> {
        let retention_period = crate::settings::get_recording_retention_period(&self.app_handle);

        match retention_period {
            crate::settings::RecordingRetentionPeriod::Never => {
                // Don't delete anything
                return Ok(());
            }
            crate::settings::RecordingRetentionPeriod::PreserveLimit => {
                // Use the old count-based logic with history_limit
                let limit = crate::settings::get_history_limit(&self.app_handle);
                return self.cleanup_by_count(limit);
            }
            _ => {
                // Use time-based logic
                return self.cleanup_by_time(retention_period);
            }
        }
    }

    fn delete_entries_and_files(&self, entries: &[(i64, String)]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }

        let conn = self.get_connection()?;
        let mut deleted_count = 0;

        for (id, file_name) in entries {
            // Delete database entry
            conn.execute(
                "DELETE FROM transcription_history WHERE id = ?1",
                params![id],
            )?;

            // Delete WAV file
            let file_path = self.recordings_dir.join(file_name);
            if file_path.exists() {
                if let Err(e) = fs::remove_file(&file_path) {
                    error!("Failed to delete WAV file {}: {}", file_name, e);
                } else {
                    debug!("Deleted old WAV file: {}", file_name);
                    deleted_count += 1;
                }
            }
        }

        Ok(deleted_count)
    }

    fn cleanup_by_count(&self, limit: usize) -> Result<()> {
        let conn = self.get_connection()?;

        // Unsaved dictations, newest first. Transcribed files are only ever
        // deleted explicitly, and don't count toward the limit.
        let mut stmt = conn.prepare(
            "SELECT id, file_name FROM transcription_history WHERE saved = 0 AND source_name IS NULL ORDER BY timestamp DESC "
        )?;

        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>("id")?, row.get::<_, String>("file_name")?))
        })?;

        let mut entries: Vec<(i64, String)> = Vec::new();
        for row in rows {
            entries.push(row?);
        }

        if entries.len() > limit {
            let entries_to_delete = &entries[limit..];
            let deleted_count = self.delete_entries_and_files(entries_to_delete)?;

            if deleted_count > 0 {
                debug!("Cleaned up {deleted_count} old history entries by count.");
            }
        }

        Ok(())
    }

    fn cleanup_by_time(
        &self,
        retention_period: crate::settings::RecordingRetentionPeriod,
    ) -> Result<()> {
        let conn = self.get_connection()?;

        // Calculate cutoff timestamp (current time minus retention period)
        let now = Utc::now().timestamp();
        let cutoff_timestamp = match retention_period {
            crate::settings::RecordingRetentionPeriod::Days3 => now - (3 * 24 * 60 * 60), // 3 days in seconds
            crate::settings::RecordingRetentionPeriod::Weeks2 => now - (2 * 7 * 24 * 60 * 60), // 2 weeks in seconds
            crate::settings::RecordingRetentionPeriod::Months3 => now - (3 * 30 * 24 * 60 * 60), // 3 months in seconds (approximate)
            _ => unreachable!("should not be reached."),
        };

        // Unsaved dictations older than the cutoff; transcribed files are
        // only ever deleted explicitly.
        let mut stmt = conn.prepare(
            "SELECT id, file_name FROM transcription_history WHERE saved = 0 AND source_name IS NULL AND timestamp < ?1",
        )?;

        let rows = stmt.query_map(params![cutoff_timestamp], |row| {
            Ok((row.get::<_, i64>("id")?, row.get::<_, String>("file_name")?))
        })?;

        let mut entries_to_delete: Vec<(i64, String)> = Vec::new();
        for row in rows {
            entries_to_delete.push(row?);
        }

        let deleted_count = self.delete_entries_and_files(&entries_to_delete)?;

        if deleted_count > 0 {
            debug!(
                "Cleaned up {} old history entries based on retention period.",
                deleted_count
            );
        }

        Ok(())
    }

    pub async fn get_history_entries(
        &self,
        cursor: Option<i64>,
        limit: Option<usize>,
    ) -> Result<PaginatedHistory> {
        let conn = self.get_connection()?;
        let limit = limit.map(|l| l.min(100));

        let mut entries: Vec<HistoryEntry> = match (cursor, limit) {
            (Some(cursor_id), Some(lim)) => {
                let fetch_count = (lim + 1) as i64;
                let mut stmt = conn.prepare(
                    "SELECT id, file_name, timestamp, saved, title, transcription_text, delivered_text, post_processed_text, post_process_prompt, post_process_requested, model_id, routed, routing_result, tags, ground_truth, quality, speech_speed, file_name_vad, source_name
                     FROM transcription_history
                     WHERE id < ?1
                     ORDER BY id DESC
                     LIMIT ?2",
                )?;
                let result = stmt
                    .query_map(params![cursor_id, fetch_count], Self::map_history_entry)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                result
            }
            (None, Some(lim)) => {
                let fetch_count = (lim + 1) as i64;
                let mut stmt = conn.prepare(
                    "SELECT id, file_name, timestamp, saved, title, transcription_text, delivered_text, post_processed_text, post_process_prompt, post_process_requested, model_id, routed, routing_result, tags, ground_truth, quality, speech_speed, file_name_vad, source_name
                     FROM transcription_history
                     ORDER BY id DESC
                     LIMIT ?1",
                )?;
                let result = stmt
                    .query_map(params![fetch_count], Self::map_history_entry)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                result
            }
            (_, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, file_name, timestamp, saved, title, transcription_text, delivered_text, post_processed_text, post_process_prompt, post_process_requested, model_id, routed, routing_result, tags, ground_truth, quality, speech_speed, file_name_vad, source_name
                     FROM transcription_history
                     ORDER BY id DESC ",
                )?;
                let result = stmt
                    .query_map([], Self::map_history_entry)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                result
            }
        };

        let has_more = limit.is_some_and(|lim| entries.len() > lim);
        if has_more {
            entries.pop();
        }

        Ok(PaginatedHistory { entries, has_more })
    }

    #[cfg(test)]
    fn get_latest_entry_with_conn(conn: &Connection) -> Result<Option<HistoryEntry>> {
        let mut stmt = conn.prepare(
            "SELECT
                id,
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                delivered_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                model_id,
                routed,
                routing_result,
                tags,
                ground_truth,
                quality,
                speech_speed,
                file_name_vad
             FROM transcription_history
             ORDER BY timestamp DESC
             LIMIT 1",
        )?;

        let entry = stmt.query_row([], Self::map_history_entry).optional()?;
        Ok(entry)
    }

    /// Get the latest entry with non-empty transcription text. Files are
    /// left out: a long file's transcript is never the "last transcript".
    pub fn get_latest_completed_entry(&self) -> Result<Option<HistoryEntry>> {
        let conn = self.get_connection()?;
        Self::get_latest_completed_entry_with_conn(&conn)
    }

    fn get_latest_completed_entry_with_conn(conn: &Connection) -> Result<Option<HistoryEntry>> {
        let mut stmt = conn.prepare(
            "SELECT
                id,
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                delivered_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                model_id,
                routed,
                routing_result,
                tags,
                ground_truth,
                quality,
                speech_speed,
                file_name_vad
             FROM transcription_history
             WHERE LENGTH(transcription_text) > 0 AND source_name IS NULL
             ORDER BY timestamp DESC
             LIMIT 1",
        )?;

        let entry = stmt.query_row([], Self::map_history_entry).optional()?;
        Ok(entry)
    }

    pub async fn toggle_saved_status(&self, id: i64) -> Result<()> {
        let conn = self.get_connection()?;

        // Get current saved status
        let current_saved: bool = conn.query_row(
            "SELECT saved FROM transcription_history WHERE id = ?1",
            params![id],
            |row| row.get("saved"),
        )?;

        let new_saved = !current_saved;

        conn.execute(
            "UPDATE transcription_history SET saved = ?1 WHERE id = ?2",
            params![new_saved, id],
        )?;

        debug!("Toggled saved status for entry {}: {}", id, new_saved);

        // Emit history updated event
        if let Err(e) = (HistoryUpdate::Toggled { id }).emit(&self.app_handle) {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(())
    }

    /// Update tags for a history entry.
    /// Tags should be a JSON array string like `["fast", "test"]` or None to clear.
    pub async fn update_tags(&self, id: i64, tags: Option<String>) -> Result<()> {
        let conn = self.get_connection()?;

        conn.execute(
            "UPDATE transcription_history SET tags = ?1 WHERE id = ?2",
            params![tags, id],
        )?;

        debug!("Updated tags for entry {}: {:?}", id, tags);

        // Get the updated entry to emit
        let entry = self.get_entry_by_id(id).await?;
        if let Some(entry) = entry {
            if let Err(e) = (HistoryUpdate::Updated { entry }).emit(&self.app_handle) {
                error!("Failed to emit history-updated event: {}", e);
            }
        }

        Ok(())
    }

    /// Update metadata (ground_truth, quality, speech_speed) for a history entry.
    /// Used for data tagging in the experiment system.
    pub async fn update_metadata(
        &self,
        id: i64,
        ground_truth: Option<String>,
        quality: Option<String>,
        speech_speed: Option<String>,
    ) -> Result<()> {
        let conn = self.get_connection()?;

        if let Some(gt) = &ground_truth {
            conn.execute(
                "UPDATE transcription_history SET ground_truth = ?1 WHERE id = ?2",
                params![gt, id],
            )?;
        }

        if let Some(q) = &quality {
            conn.execute(
                "UPDATE transcription_history SET quality = ?1 WHERE id = ?2",
                params![q, id],
            )?;
        }

        if let Some(ss) = &speech_speed {
            conn.execute(
                "UPDATE transcription_history SET speech_speed = ?1 WHERE id = ?2",
                params![ss, id],
            )?;
        }

        debug!(
            "Updated metadata for entry {}: ground_truth={:?}, quality={:?}, speech_speed={:?}",
            id, ground_truth, quality, speech_speed
        );

        // Get the updated entry to emit
        let entry = self.get_entry_by_id(id).await?;
        if let Some(entry) = entry {
            if let Err(e) = (HistoryUpdate::Updated { entry }).emit(&self.app_handle) {
                error!("Failed to emit history-updated event: {}", e);
            }
        }

        Ok(())
    }

    pub fn get_audio_file_path(&self, file_name: &str) -> PathBuf {
        self.recordings_dir.join(file_name)
    }

    /// Get the total number of history entries (for benchmark eligibility check).
    pub fn get_history_count(&self) -> Result<usize> {
        let conn = self.get_connection()?;
        let count: usize =
            conn.query_row("SELECT COUNT(*) FROM transcription_history ", [], |row| {
                row.get::<_, i64>(0)
            })? as usize;
        Ok(count)
    }

    /// Get the N most recent history entries (for benchmarking audio clips).
    pub async fn get_recent_entries(&self, limit: usize) -> Result<Vec<HistoryEntry>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT
                id,
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                delivered_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                model_id,
                routed,
                routing_result,
                tags,
                ground_truth,
                quality,
                speech_speed,
                file_name_vad
             FROM transcription_history
             ORDER BY timestamp DESC
             LIMIT ?1",
        )?;

        let entries = stmt
            .query_map([limit as i64], Self::map_history_entry)?
            .filter_map(|e| e.ok())
            .collect::<Vec<_>>();

        Ok(entries)
    }

    pub async fn get_entry_by_id(&self, id: i64) -> Result<Option<HistoryEntry>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT
                id,
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                delivered_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                model_id,
                routed,
                routing_result,
                tags,
                ground_truth,
                quality,
                speech_speed,
                file_name_vad
             FROM transcription_history
             WHERE id = ?1",
        )?;

        let entry = stmt.query_row([id], Self::map_history_entry).optional()?;

        Ok(entry)
    }

    pub async fn delete_entry(&self, id: i64) -> Result<()> {
        let conn = self.get_connection()?;

        // Get the entry to find the file name
        if let Some(entry) = self.get_entry_by_id(id).await? {
            // Delete the audio file first
            let file_path = self.get_audio_file_path(&entry.file_name);
            if file_path.exists() {
                if let Err(e) = fs::remove_file(&file_path) {
                    error!("Failed to delete audio file {}: {}", entry.file_name, e);
                    // Continue with database deletion even if file deletion fails
                }
            }
        }

        // Delete from database
        conn.execute(
            "DELETE FROM transcription_history WHERE id = ?1",
            params![id],
        )?;

        debug!("Deleted history entry with id: {}", id);

        // Emit history updated event
        if let Err(e) = (HistoryUpdate::Deleted { id }).emit(&self.app_handle) {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(())
    }

    /// Export all history entries as a JSON string.
    /// Returns the JSON content so the caller can write it to a file.
    pub fn export_history_json(&self) -> Result<String> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, file_name, timestamp, saved, title, transcription_text,
                    delivered_text, post_processed_text, post_process_prompt, post_process_requested,
                    model_id, routed, routing_result, tags, ground_truth, quality, speech_speed,
                    file_name_vad
             FROM transcription_history
             ORDER BY id DESC",
        )?;
        let entries: Vec<HistoryEntry> = stmt
            .query_map([], Self::map_history_entry)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let json = serde_json::to_string_pretty(&entries)?;
        info!("Exported {} history entries as JSON", entries.len());
        Ok(json)
    }

    /// Export all history entries as CSV.
    /// Returns the CSV content so the caller can write it to a file.
    pub fn export_history_csv(&self) -> Result<String> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, file_name, timestamp, saved, title, transcription_text,
                    delivered_text, post_processed_text, post_process_prompt, post_process_requested,
                    model_id, routed, routing_result, tags, ground_truth, quality, speech_speed,
                    file_name_vad
             FROM transcription_history
             ORDER BY id DESC",
        )?;
        let entries: Vec<HistoryEntry> = stmt
            .query_map([], Self::map_history_entry)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut wtr = Writer::from_writer(Vec::new());
        // Write header
        wtr.write_record([
            "id",
            "file_name",
            "timestamp",
            "saved",
            "title",
            "transcription_text",
            "post_processed_text",
            "post_process_prompt",
            "post_process_requested",
            "model_id",
            "routed",
            "routing_result",
            "tags",
            "ground_truth",
            "quality",
            "speech_speed",
            "file_name_vad",
        ])?;

        for entry in &entries {
            wtr.write_record(&[
                entry.id.to_string(),
                entry.file_name.clone(),
                entry.timestamp.to_string(),
                entry.saved.to_string(),
                entry.title.clone(),
                entry.transcription_text.clone(),
                entry.post_processed_text.clone().unwrap_or_default(),
                entry.post_process_prompt.clone().unwrap_or_default(),
                entry.post_process_requested.to_string(),
                entry.model_id.clone().unwrap_or_default(),
                entry.routed.to_string(),
                entry.routing_result.clone().unwrap_or_default(),
                entry.tags.clone().unwrap_or_default(),
                entry.ground_truth.clone().unwrap_or_default(),
                entry.quality.clone().unwrap_or_default(),
                entry.speech_speed.clone().unwrap_or_default(),
                entry.file_name_vad.clone().unwrap_or_default(),
            ])?;
        }

        let csv_bytes = wtr
            .into_inner()
            .map_err(|e| anyhow!("CSV write error: {}", e))?;
        let csv_string = String::from_utf8(csv_bytes)?;
        info!("Exported {} history entries as CSV", entries.len());
        Ok(csv_string)
    }

    fn format_timestamp_title(&self, timestamp: i64) -> String {
        if let Some(utc_datetime) = DateTime::from_timestamp(timestamp, 0) {
            // Convert UTC to local timezone
            let local_datetime = utc_datetime.with_timezone(&Local);
            local_datetime.format("%B %e, %Y - %l:%M%P ").to_string()
        } else {
            format!("Recording {}", timestamp)
        }
    }

    // ========== Experiment Management ==========

    /// Create a new experiment group for a saved recording
    pub async fn create_experiment_group(
        &self,
        recording_id: i64,
        original_transcript: String,
    ) -> Result<ExperimentGroup> {
        let conn = self.get_connection()?;
        let created_at = Utc::now().timestamp();

        conn.execute(
            "INSERT INTO experiment_groups (
                recording_id,
                original_transcript,
                ground_truth,
                speech_speed,
                recording_quality,
                created_at,
                is_complete,
                notes
            ) VALUES (?1, ?2, NULL, 'normal', 'good', ?3, 0, NULL)",
            params![recording_id, original_transcript, created_at],
        )?;

        let id = conn.last_insert_rowid();

        let group = ExperimentGroup {
            id,
            recording_id,
            original_transcript,
            ground_truth: None,
            speech_speed: "normal".to_string(),
            recording_quality: "good".to_string(),
            created_at,
            is_complete: false,
            notes: None,
        };

        debug!(
            "Created experiment group {} for recording {}",
            id, recording_id
        );
        Ok(group)
    }

    /// Get experiment group by recording ID
    pub async fn get_experiment_group_by_recording(
        &self,
        recording_id: i64,
    ) -> Result<Option<ExperimentGroup>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, recording_id, original_transcript, ground_truth, speech_speed, recording_quality, created_at, is_complete, notes
             FROM experiment_groups
             WHERE recording_id = ?1",
        )?;

        let group = stmt
            .query_row([recording_id], |row| {
                Ok(ExperimentGroup {
                    id: row.get(0)?,
                    recording_id: row.get(1)?,
                    original_transcript: row.get(2)?,
                    ground_truth: row.get(3)?,
                    speech_speed: row.get(4)?,
                    recording_quality: row.get(5)?,
                    created_at: row.get(6)?,
                    is_complete: row.get(7)?,
                    notes: row.get(8)?,
                })
            })
            .optional()?;

        Ok(group)
    }

    /// Update experiment group (ground truth, speech speed, quality, etc.)
    pub async fn update_experiment_group(
        &self,
        id: i64,
        ground_truth: Option<String>,
        speech_speed: Option<String>,
        recording_quality: Option<String>,
        notes: Option<String>,
        is_complete: Option<bool>,
    ) -> Result<ExperimentGroup> {
        let conn = self.get_connection()?;

        // Build UPDATE query with concrete parameters
        if ground_truth.is_some() {
            conn.execute(
                "UPDATE experiment_groups SET ground_truth = ?1 WHERE id = ?2",
                params![ground_truth, id],
            )?;
        }
        if let Some(speed) = speech_speed {
            conn.execute(
                "UPDATE experiment_groups SET speech_speed = ?1 WHERE id = ?2",
                params![speed, id],
            )?;
        }
        if let Some(quality) = recording_quality {
            conn.execute(
                "UPDATE experiment_groups SET recording_quality = ?1 WHERE id = ?2",
                params![quality, id],
            )?;
        }
        if notes.is_some() {
            conn.execute(
                "UPDATE experiment_groups SET notes = ?1 WHERE id = ?2",
                params![notes, id],
            )?;
        }
        if let Some(complete) = is_complete {
            conn.execute(
                "UPDATE experiment_groups SET is_complete = ?1 WHERE id = ?2",
                params![complete as i32, id],
            )?;
        }

        drop(conn);
        self.get_experiment_group_by_id(id)
            .await?
            .ok_or_else(|| anyhow!("Experiment group {} not found after update", id))
    }

    /// Get experiment group by ID
    pub async fn get_experiment_group_by_id(&self, id: i64) -> Result<Option<ExperimentGroup>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, recording_id, original_transcript, ground_truth, speech_speed, recording_quality, created_at, is_complete, notes
             FROM experiment_groups
             WHERE id = ?1",
        )?;

        let group = stmt
            .query_row([id], |row| {
                Ok(ExperimentGroup {
                    id: row.get(0)?,
                    recording_id: row.get(1)?,
                    original_transcript: row.get(2)?,
                    ground_truth: row.get(3)?,
                    speech_speed: row.get(4)?,
                    recording_quality: row.get(5)?,
                    created_at: row.get(6)?,
                    is_complete: row.get(7)?,
                    notes: row.get(8)?,
                })
            })
            .optional()?;

        Ok(group)
    }

    /// Add a transcription variant to an experiment group
    pub async fn add_variant(
        &self,
        experiment_group_id: i64,
        model_id: String,
        parameters: String,
        transcription_text: String,
    ) -> Result<TranscriptionVariant> {
        let conn = self.get_connection()?;
        let created_at = Utc::now().timestamp();

        conn.execute(
            "INSERT INTO transcription_variants (
                experiment_group_id,
                model_id,
                parameters,
                transcription_text,
                match_score,
                ranking,
                is_acceptable,
                created_at,
                notes
            ) VALUES (?1, ?2, ?3, ?4, NULL, NULL, 0, ?5, NULL)",
            params![
                experiment_group_id,
                model_id,
                parameters,
                transcription_text,
                created_at
            ],
        )?;

        let id = conn.last_insert_rowid();

        Ok(TranscriptionVariant {
            id,
            experiment_group_id,
            model_id,
            parameters,
            transcription_text,
            match_score: None,
            ranking: None,
            is_acceptable: false,
            created_at,
            notes: None,
        })
    }

    /// Get all variants for an experiment group
    pub async fn get_variants_for_experiment(
        &self,
        experiment_group_id: i64,
    ) -> Result<Vec<TranscriptionVariant>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, experiment_group_id, model_id, parameters, transcription_text, match_score, ranking, is_acceptable, created_at, notes
             FROM transcription_variants
             WHERE experiment_group_id = ?1
             ORDER BY ranking ASC NULLS LAST, created_at ASC",
        )?;

        let variants = stmt
            .query_map([experiment_group_id], |row| {
                Ok(TranscriptionVariant {
                    id: row.get(0)?,
                    experiment_group_id: row.get(1)?,
                    model_id: row.get(2)?,
                    parameters: row.get(3)?,
                    transcription_text: row.get(4)?,
                    match_score: row.get(5)?,
                    ranking: row.get(6)?,
                    is_acceptable: row.get(7)?,
                    created_at: row.get(8)?,
                    notes: row.get(9)?,
                })
            })?
            .filter_map(|v| v.ok())
            .collect();

        Ok(variants)
    }

    /// Update a variant (ranking, acceptability, notes, match score)
    pub async fn update_variant(
        &self,
        id: i64,
        ranking: Option<i32>,
        is_acceptable: Option<bool>,
        notes: Option<String>,
        match_score: Option<f32>,
    ) -> Result<TranscriptionVariant> {
        let conn = self.get_connection()?;

        // Update each field separately to avoid dynamic trait objects
        if let Some(r) = ranking {
            conn.execute(
                "UPDATE transcription_variants SET ranking = ?1 WHERE id = ?2",
                params![r, id],
            )?;
        }
        if let Some(acc) = is_acceptable {
            conn.execute(
                "UPDATE transcription_variants SET is_acceptable = ?1 WHERE id = ?2",
                params![acc as i32, id],
            )?;
        }
        if notes.is_some() {
            conn.execute(
                "UPDATE transcription_variants SET notes = ?1 WHERE id = ?2",
                params![notes, id],
            )?;
        }
        if let Some(score) = match_score {
            conn.execute(
                "UPDATE transcription_variants SET match_score = ?1 WHERE id = ?2",
                params![score, id],
            )?;
        }

        drop(conn);
        self.get_variant_by_id(id)
            .await?
            .ok_or_else(|| anyhow!("Variant {} not found after update", id))
    }

    /// Get variant by ID
    pub async fn get_variant_by_id(&self, id: i64) -> Result<Option<TranscriptionVariant>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, experiment_group_id, model_id, parameters, transcription_text, match_score, ranking, is_acceptable, created_at, notes
             FROM transcription_variants
             WHERE id = ?1",
        )?;

        let variant = stmt
            .query_row([id], |row| {
                Ok(TranscriptionVariant {
                    id: row.get(0)?,
                    experiment_group_id: row.get(1)?,
                    model_id: row.get(2)?,
                    parameters: row.get(3)?,
                    transcription_text: row.get(4)?,
                    match_score: row.get(5)?,
                    ranking: row.get(6)?,
                    is_acceptable: row.get(7)?,
                    created_at: row.get(8)?,
                    notes: row.get(9)?,
                })
            })
            .optional()?;

        Ok(variant)
    }

    /// Get all complete experiment groups (with ground truth and at least one variant)
    pub async fn get_complete_experiment_groups(&self) -> Result<Vec<ExperimentGroup>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT eg.id, eg.recording_id, eg.original_transcript, eg.ground_truth, eg.speech_speed, eg.recording_quality, eg.created_at, eg.is_complete, eg.notes
             FROM experiment_groups eg
             INNER JOIN transcription_variants tv ON eg.id = tv.experiment_group_id
             WHERE eg.ground_truth IS NOT NULL
             ORDER BY eg.created_at DESC",
        )?;

        let groups = stmt
            .query_map([], |row| {
                Ok(ExperimentGroup {
                    id: row.get(0)?,
                    recording_id: row.get(1)?,
                    original_transcript: row.get(2)?,
                    ground_truth: row.get(3)?,
                    speech_speed: row.get(4)?,
                    recording_quality: row.get(5)?,
                    created_at: row.get(6)?,
                    is_complete: row.get(7)?,
                    notes: row.get(8)?,
                })
            })?
            .filter_map(|g| g.ok())
            .collect();

        Ok(groups)
    }

    /// Compute usage statistics from the transcription history.
    pub fn get_usage_stats(&self) -> Result<UsageStats> {
        let conn = self.get_connection()?;
        let now = Utc::now();
        let today_start = now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("valid midnight time");
        let today_timestamp = today_start.and_utc().timestamp();

        // Total transcriptions with non-empty text
        let total_transcriptions: usize = conn.query_row(
            "SELECT COUNT(*) FROM transcription_history WHERE LENGTH(transcription_text) > 0",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize;

        // Total words (space-separated count)
        let total_words: usize = conn.query_row(
            "SELECT COALESCE(SUM(LENGTH(TRIM(transcription_text)) - LENGTH(REPLACE(TRIM(transcription_text), ' ', '')) + 1), 0)
             FROM transcription_history WHERE LENGTH(transcription_text) > 0",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize;

        // Today's transcriptions
        let today_transcriptions: usize = conn.query_row(
            "SELECT COUNT(*) FROM transcription_history WHERE LENGTH(transcription_text) > 0 AND timestamp >= ?1",
            params![today_timestamp],
            |row| row.get::<_, i64>(0),
        )? as usize;

        // Today's words
        let today_words: usize = conn.query_row(
            "SELECT COALESCE(SUM(LENGTH(TRIM(transcription_text)) - LENGTH(REPLACE(TRIM(transcription_text), ' ', '')) + 1), 0)
             FROM transcription_history WHERE LENGTH(transcription_text) > 0 AND timestamp >= ?1",
            params![today_timestamp],
            |row| row.get::<_, i64>(0),
        )? as usize;

        // Daily stats for last 30 days
        let thirty_days_ago = now - chrono::Duration::days(30);
        let thirty_days_ago_ts = thirty_days_ago.timestamp();

        let mut stmt = conn.prepare(
            "SELECT DATE(timestamp, 'unixepoch') as day, COUNT(*),
                    COALESCE(SUM(LENGTH(TRIM(transcription_text)) - LENGTH(REPLACE(TRIM(transcription_text), ' ', '')) + 1), 0)
             FROM transcription_history
             WHERE LENGTH(transcription_text) > 0 AND timestamp >= ?1
             GROUP BY day ORDER BY day",
        )?;

        let daily_stats: Vec<(String, usize, usize)> = stmt
            .query_map(params![thirty_days_ago_ts], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as usize,
                    row.get::<_, i64>(2)? as usize,
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();

        // Get all distinct days with transcriptions, ordered descending
        let mut streak_stmt = conn.prepare(
            "SELECT DISTINCT DATE(timestamp, 'unixepoch') as day
             FROM transcription_history WHERE LENGTH(transcription_text) > 0
             ORDER BY day DESC",
        )?;

        let all_days: Vec<String> = streak_stmt
            .query_map([], |row| row.get(0))?
            .filter_map(|r| r.ok())
            .collect();

        let today_str = now.date_naive().format("%Y-%m-%d").to_string();

        // Current streak: count consecutive days ending today (or yesterday if today is empty)
        let mut current_streak = 0usize;
        let mut expected_date = now.date_naive();

        // Check if today has entries; if not, start from yesterday
        if all_days.first().map(|d| d.as_str()) != Some(&today_str) {
            expected_date = expected_date - chrono::Duration::days(1);
        }

        let expected_str_first = expected_date.format("%Y-%m-%d").to_string();
        if all_days.first().map(|d| d.as_str()) == Some(&expected_str_first) {
            current_streak = 1;
            let mut prev_expected = expected_date - chrono::Duration::days(1);
            for day_str in all_days.iter().skip(1) {
                let expected = prev_expected.format("%Y-%m-%d").to_string();
                if day_str == &expected {
                    current_streak += 1;
                    prev_expected = prev_expected - chrono::Duration::days(1);
                } else {
                    break;
                }
            }
        }

        // Longest streak
        let mut longest_streak = 0usize;
        let mut streak = 0usize;
        let mut prev_date: Option<NaiveDate> = None;

        for day_str in all_days.iter().rev() {
            if let Ok(date) = NaiveDate::parse_from_str(day_str, "%Y-%m-%d") {
                if let Some(prev) = prev_date {
                    if (date - prev).num_days() == 1 {
                        streak += 1;
                    } else {
                        streak = 1;
                    }
                } else {
                    streak = 1;
                }
                if streak > longest_streak {
                    longest_streak = streak;
                }
                prev_date = Some(date);
            }
        }
        longest_streak = longest_streak.max(current_streak);

        // Estimated minutes saved:
        // Average typing speed: ~40 WPM  → time to type N words = N / 40 minutes
        // Average speech speed: ~130 WPM  → time to speak N words = N / 130 minutes
        // Time saved per word = 1/40 - 1/130 ≈ 0.0173 minutes
        let estimated_minutes_saved = total_words as f64 * (1.0 / 40.0 - 1.0 / 130.0);

        Ok(UsageStats {
            total_transcriptions,
            total_words,
            today_transcriptions,
            today_words,
            estimated_minutes_saved,
            current_streak_days: current_streak,
            longest_streak_days: longest_streak,
            daily_stats,
        })
    }
}

/// Usage statistics computed from the transcription history.
#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct UsageStats {
    /// Total number of transcriptions ever completed (non-empty text)
    pub total_transcriptions: usize,
    /// Total words transcribed across all sessions
    pub total_words: usize,
    /// Number of transcriptions today (UTC)
    pub today_transcriptions: usize,
    /// Words transcribed today
    pub today_words: usize,
    /// Estimated minutes saved (words / 40 typing WPM − words / 130 speech WPM)
    pub estimated_minutes_saved: f64,
    /// Consecutive days with at least one transcription (counting back from today/yesterday)
    pub current_streak_days: usize,
    /// Longest streak ever
    pub longest_streak_days: usize,
    /// Daily stats for the last 30 days: (date "YYYY-MM-DD", transcription count, word count)
    pub daily_stats: Vec<(String, usize, usize)>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};

    fn setup_conn() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open in-memory database ");
        // Build the test schema through the real migration chain so the fixture
        // can never drift from the production schema (e.g. when a migration
        // adds a column like file_name_vad that the SELECT queries expect).
        let migrations = Migrations::new(MIGRATIONS.to_vec());
        migrations
            .to_latest(&mut conn)
            .expect("apply history migrations ");
        // Production adds source_name after the migrations (no version bump),
        // so the fixture does too.
        HistoryManager::ensure_source_name_column(&conn).expect("add the source_name column ");
        conn
    }

    fn insert_entry(conn: &Connection, timestamp: i64, text: &str, post_processed: Option<&str>) {
        conn.execute(
            "INSERT INTO transcription_history (
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                model_id,
                routed,
                routing_result,
                tags,
                ground_truth,
                quality,
                speech_speed
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                format!("handy-{timestamp}.wav "),
                timestamp,
                false,
                format!("Recording {}", timestamp),
                text,
                post_processed,
                Option::<String>::None,
                false,
                Option::<String>::None,
                false,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
            ],
        )
        .expect("insert history entry ");
    }

    fn user_version(conn: &Connection) -> i32 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version")
    }

    #[test]
    fn migrating_adds_source_name_without_raising_the_version() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        let migrations = Migrations::new(MIGRATIONS.to_vec());
        migrations.to_latest(&mut conn).expect("apply migrations");
        HistoryManager::ensure_source_name_column(&conn).expect("add the source_name column");
        assert!(HistoryManager::has_column(&conn, "source_name").expect("read table info"));
        assert_eq!(user_version(&conn), MIGRATIONS.len() as i32);

        // Opening it again changes nothing.
        HistoryManager::ensure_source_name_column(&conn).expect("add the column again");
        assert_eq!(user_version(&conn), MIGRATIONS.len() as i32);
    }

    #[test]
    fn a_database_from_a_newer_handy_still_opens() {
        // The fork's init_database clamps a too-new user_version back to the
        // current migrations (verify_and_fix_schema); this test covers the
        // part this file owns: the column is still added, and the database
        // keeps working, either way.
        let mut conn = setup_conn();
        conn.execute(
            "ALTER TABLE transcription_history ADD COLUMN from_the_future TEXT",
            [],
        )
        .expect("add newer column");
        conn.pragma_update(None, "user_version", MIGRATIONS.len() as i32 + 3)
            .expect("set newer version");

        HistoryManager::ensure_source_name_column(&conn).expect("open newer database");
        insert_entry(&conn, 100, "still works", None);
        let entry = HistoryManager::get_latest_entry_with_conn(&conn)
            .expect("fetch latest entry")
            .expect("entry exists");
        assert_eq!(entry.transcription_text, "still works");
    }

    #[test]
    fn get_latest_completed_entry_skips_files() {
        let conn = setup_conn();
        HistoryManager::ensure_source_name_column(&conn).expect("add the source_name column");
        insert_entry(&conn, 100, "dictated", None);
        conn.execute(
            "INSERT INTO transcription_history (file_name, timestamp, saved, title, transcription_text, source_name)
             VALUES ('handy-file-1.wav', 200, 1, 'file', 'from a file', 'talk.mp3')",
            [],
        )
        .expect("insert file entry");

        let entry = HistoryManager::get_latest_completed_entry_with_conn(&conn)
            .expect("fetch latest completed entry")
            .expect("completed entry exists");

        assert_eq!(entry.transcription_text, "dictated");
    }

    #[test]
    fn get_latest_entry_returns_none_when_empty() {
        let conn = setup_conn();
        let entry = HistoryManager::get_latest_entry_with_conn(&conn).expect("fetch latest entry ");
        assert!(entry.is_none());
    }

    #[test]
    fn get_latest_entry_returns_newest_entry() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "first", None);
        insert_entry(&conn, 200, "second", Some("processed"));

        let entry = HistoryManager::get_latest_entry_with_conn(&conn)
            .expect("fetch latest entry ")
            .expect("entry exists ");

        assert_eq!(entry.timestamp, 200);
        assert_eq!(entry.transcription_text, "second");
        assert_eq!(entry.post_processed_text.as_deref(), Some("processed"));
    }

    #[test]
    fn get_latest_completed_entry_returns_only_nonempty() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "completed", None);
        insert_entry(&conn, 200, "", None);

        let entry = HistoryManager::get_latest_completed_entry_with_conn(&conn)
            .expect("should find completed entry ")
            .expect("completed entry found ");

        assert_eq!(entry.timestamp, 100);
        assert_eq!(entry.transcription_text, "completed");
    }

    /// Insert an entry with a delivered_text value, mirroring the production
    /// INSERT in `save_entry_with_vad` (the manager needs an AppHandle, which
    /// unit tests don't have — same reason `insert_entry` writes raw SQL).
    fn insert_with_delivered(
        conn: &Connection,
        timestamp: i64,
        text: &str,
        delivered: &str,
    ) -> i64 {
        conn.execute(
            "INSERT INTO transcription_history (
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                delivered_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                model_id,
                routed,
                file_name_vad
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                format!("handy-{timestamp}.wav "),
                timestamp,
                false,
                format!("Recording {}", timestamp),
                text,
                delivered,
                Option::<String>::None,
                Option::<String>::None,
                false,
                Option::<String>::None,
                false,
                Option::<String>::None,
            ],
        )
        .expect("insert history entry with delivered text ");
        conn.last_insert_rowid()
    }

    #[test]
    fn delivered_text_round_trips_through_real_select() {
        let conn = setup_conn();
        let id = insert_with_delivered(&conn, 100, "spoken words", "spoken [[Target|Alias]]");

        // Read back through a SELECT backing a production method, not a test-only query.
        let entry = HistoryManager::get_latest_completed_entry_with_conn(&conn)
            .expect("should find completed entry ")
            .expect("completed entry found ");

        assert_eq!(entry.id, id);
        assert_eq!(entry.transcription_text, "spoken words");
        assert_eq!(
            entry.delivered_text.as_deref(),
            Some("spoken [[Target|Alias]]")
        );
    }

    #[test]
    fn update_transcription_clears_delivered_text() {
        let conn = setup_conn();
        let id = insert_with_delivered(&conn, 100, "spoken words", "pasted [[Target|Alias]]");

        let entry = HistoryManager::update_transcription_with_conn(
            &conn,
            id,
            "retried words".to_string(),
            None,
            None,
            None,
        )
        .expect("update transcription ");

        assert_eq!(entry.transcription_text, "retried words");
        assert_eq!(entry.delivered_text, None);
    }
}
