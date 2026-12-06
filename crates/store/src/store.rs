use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};
use std::str::FromStr;

use crate::ids::new_run_id;
use crate::{Lane, LaneEvent, Run, StoreError};

macro_rules! lane_from_query_row {
    ($row:expr) => {
        Lane {
            run_id: $row.run_id,
            idx: $row.idx,
            variant_json: $row.variant_json,
            sprite_name: $row.sprite_name,
            impl_url: $row.impl_url,
            state: $row.state,
            revisions: $row.revisions,
            self_heal_attempts: $row.self_heal_attempts,
            impl_model: $row.impl_model,
            impl_summary: $row.impl_summary,
            impl_files: $row.impl_files,
            impl_started_at: $row.impl_started_at,
            impl_deadline: $row.impl_deadline,
            val_model: $row.val_model,
            val_verdict: $row.val_verdict,
            val_summary: $row.val_summary,
            val_quality: $row.val_quality,
            val_started_at: $row.val_started_at,
            val_deadline: $row.val_deadline,
            val_report_json: $row.val_report_json,
            tarball_path: $row.tarball_path,
            tokei_json: $row.tokei_json,
            screenshot_path: $row.screenshot_path,
            screenshot_state: $row.screenshot_state,
            local_path: $row.local_path,
            console_tail: $row.console_tail,
            cost_usd: $row.cost_usd,
            error: $row.error,
        }
    };
}

#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        // WAL + a generous busy timeout: the pipeline writes continuously
        // while a run is active, and readers must never observe transient
        // SQLITE_BUSY as "row missing" (the 404-during-running bug).
        let options = sqlx::sqlite::SqliteConnectOptions::from_str(url)?
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(10)
            .connect_with(options)
            .await?;
        Ok(Self { pool })
    }

    pub async fn connect_in_memory() -> Result<Self, StoreError> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        Ok(Self { pool })
    }

    pub async fn connect_with_migrations(url: &str) -> Result<Self, StoreError> {
        let store = Self::connect(url).await?;
        store.migrate().await?;
        Ok(store)
    }

    pub async fn migrate(&self) -> Result<(), StoreError> {
        sqlx::migrate!("../../migrations").run(&self.pool).await?;
        Ok(())
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn create_run(
        &self,
        brief: &str,
        n_lanes: i64,
        created_at: i64,
    ) -> Result<Run, StoreError> {
        if n_lanes <= 0 {
            return Err(StoreError::Invalid("n_lanes must be positive".to_owned()));
        }
        let id = new_run_id();
        sqlx::query!(
            "INSERT INTO runs (id, brief, status, n_lanes, created_at) VALUES (?, ?, ?, ?, ?)",
            id,
            brief,
            "queued",
            n_lanes,
            created_at
        )
        .execute(&self.pool)
        .await?;
        self.get_run(&id)
            .await?
            .ok_or_else(|| StoreError::NotFound(id))
    }

    /// Squadron Lab chains: a follow-up run seeded from a previous run's lane
    /// (`base_run_id` = the seed source, `chain_id` = the shared descent id).
    /// Plain `create_run` stays the chain-root entry point.
    pub async fn create_chained_run(
        &self,
        brief: &str,
        n_lanes: i64,
        created_at: i64,
        base_run_id: &str,
        chain_id: &str,
    ) -> Result<Run, StoreError> {
        if n_lanes <= 0 {
            return Err(StoreError::Invalid("n_lanes must be positive".to_owned()));
        }
        let id = new_run_id();
        sqlx::query!(
            "INSERT INTO runs (id, brief, status, n_lanes, created_at, base_run_id, chain_id) VALUES (?, ?, ?, ?, ?, ?, ?)",
            id,
            brief,
            "queued",
            n_lanes,
            created_at,
            base_run_id,
            chain_id
        )
        .execute(&self.pool)
        .await?;
        self.get_run(&id)
            .await?
            .ok_or_else(|| StoreError::NotFound(id))
    }

    pub async fn get_run(&self, id: &str) -> Result<Option<Run>, StoreError> {
        let row = sqlx::query!(
            "SELECT id, brief, status, n_lanes, created_at, judge_verdict, winner_lane, total_cost_usd, finished_at, base_run_id, chain_id FROM runs WHERE id = ?",
            id
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| Run {
            // `id` is a NOT NULL primary key; the default never fires (same
            // poison-tolerant mapping as the runtime queries below).
            id: row.id.unwrap_or_default(),
            brief: row.brief,
            status: row.status,
            n_lanes: row.n_lanes,
            created_at: row.created_at,
            judge_verdict: row.judge_verdict,
            winner_lane: row.winner_lane,
            total_cost_usd: row.total_cost_usd,
            finished_at: row.finished_at,
            base_run_id: row.base_run_id,
            chain_id: row.chain_id,
        }))
    }

    pub async fn list_runs(&self) -> Result<Vec<Run>, StoreError> {
        let rows = sqlx::query!(
            "SELECT id, brief, status, n_lanes, created_at, judge_verdict, winner_lane, total_cost_usd, finished_at, base_run_id, chain_id FROM runs ORDER BY created_at DESC"
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| Run {
                // NOT NULL primary key; the default never fires.
                id: row.id.unwrap_or_default(),
                brief: row.brief,
                status: row.status,
                n_lanes: row.n_lanes,
                created_at: row.created_at,
                judge_verdict: row.judge_verdict,
                winner_lane: row.winner_lane,
                total_cost_usd: row.total_cost_usd,
                finished_at: row.finished_at,
                base_run_id: row.base_run_id,
                chain_id: row.chain_id,
            })
            .collect())
    }

    /// Review F3 #2: number of non-terminal runs (queued/running), backing the
    /// process-wide concurrent-run cap.
    pub async fn count_active_runs(&self) -> Result<i64, StoreError> {
        let n = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"n: i64\" FROM runs WHERE status IN ('queued', 'running')"
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(n)
    }

    /// Wave D queue query: the FIFO promotion order — every run still waiting
    /// in `queued` status, oldest first. Runtime (macro-free) query on
    /// purpose: new queries without an offline-cache entry follow the
    /// `set_run_n_lanes` precedent.
    pub async fn list_queued_runs(&self) -> Result<Vec<Run>, StoreError> {
        use sqlx::Row;
        let rows = sqlx::query(
            "SELECT id, brief, status, n_lanes, created_at, judge_verdict, winner_lane, total_cost_usd, finished_at, base_run_id, chain_id FROM runs WHERE status = 'queued' ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| Run {
                id: row.try_get("id").unwrap_or_default(),
                brief: row.try_get("brief").unwrap_or_default(),
                status: row.try_get("status").unwrap_or_default(),
                n_lanes: row.try_get::<i64, _>("n_lanes").unwrap_or(0),
                created_at: row.try_get::<i64, _>("created_at").unwrap_or(0),
                judge_verdict: row.try_get("judge_verdict").ok(),
                winner_lane: row.try_get("winner_lane").ok(),
                total_cost_usd: row.try_get("total_cost_usd").ok(),
                finished_at: row.try_get("finished_at").ok(),
                base_run_id: row.try_get("base_run_id").ok(),
                chain_id: row.try_get("chain_id").ok(),
            })
            .collect())
    }

    pub async fn update_run_status(&self, id: &str, status: &str) -> Result<(), StoreError> {
        let result = sqlx::query!("UPDATE runs SET status = ? WHERE id = ?", status, id)
            .execute(&self.pool)
            .await?;
        ensure(result.rows_affected(), id)
    }

    /// Wave B: brief decomposition decides the real lane count after run
    /// creation; persist it so the run row reflects the lanes that actually
    /// exist. Runtime (macro-free) query on purpose: this trivial UPDATE
    /// needs no entry in the checked-in sqlx offline cache.
    pub async fn set_run_n_lanes(&self, id: &str, n_lanes: i64) -> Result<(), StoreError> {
        let result = sqlx::query("UPDATE runs SET n_lanes = ? WHERE id = ?")
            .bind(n_lanes)
            .bind(id)
            .execute(&self.pool)
            .await?;
        ensure(result.rows_affected(), id)
    }

    pub async fn finish_run(
        &self,
        id: &str,
        status: &str,
        judge_verdict: &str,
        winner_lane: i64,
        total_cost_usd: Option<f64>,
        finished_at: i64,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE runs SET status = ?, judge_verdict = ?, winner_lane = ?, total_cost_usd = ?, finished_at = ? WHERE id = ?",
            status,
            judge_verdict,
            winner_lane,
            total_cost_usd,
            finished_at,
            id
        )
        .execute(&self.pool)
        .await?;
        ensure(result.rows_affected(), id)
    }

    /// Wave A: persist the judge's brief_fulfillment verdict ({state, evidence}
    /// JSON) for the run page's verdict card. Kept separate from `finish_run`
    /// so the plain verdict-card text contract is untouched.
    pub async fn set_judge_brief_fulfillment(
        &self,
        id: &str,
        fulfillment_json: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE runs SET judge_brief_fulfillment = ? WHERE id = ?",
            fulfillment_json,
            id
        )
        .execute(&self.pool)
        .await?;
        ensure(result.rows_affected(), id)
    }

    /// Wave A: read back the judge's brief_fulfillment verdict JSON, if the
    /// run has one (runs judged before the column existed return None).
    pub async fn get_judge_brief_fulfillment(
        &self,
        id: &str,
    ) -> Result<Option<String>, StoreError> {
        let row = sqlx::query!("SELECT judge_brief_fulfillment FROM runs WHERE id = ?", id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.and_then(|row| row.judge_brief_fulfillment))
    }

    /// Track C: persist the per-rep judge verdicts — a JSON array of the
    /// winner lane id + ladder rung each judge rep produced over the same
    /// validated lane set (null winner allowed; `[]` when no rep gated).
    /// Best-effort from the pipeline; the run's operative verdict stays the
    /// source of truth.
    pub async fn set_run_judge_verdicts(
        &self,
        id: &str,
        verdicts_json: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE runs SET judge_verdicts_json = ? WHERE id = ?",
            verdicts_json,
            id
        )
        .execute(&self.pool)
        .await?;
        ensure(result.rows_affected(), id)
    }

    /// Track C: read back the per-rep judge verdicts JSON (runs judged before
    /// the column existed return None; the column default is `'[]'`).
    pub async fn get_run_judge_verdicts(&self, id: &str) -> Result<Option<String>, StoreError> {
        let row = sqlx::query!("SELECT judge_verdicts_json FROM runs WHERE id = ?", id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| row.judge_verdicts_json))
    }

    /// Track C / F39: batched read of the per-rep judge verdicts for ALL runs
    /// in ONE query — the /runs table (and its 5s poll) used to issue one
    /// get_run_judge_verdicts per row (N+1). Runtime (macro-free) query on
    /// purpose (see `set_run_n_lanes`).
    pub async fn judge_verdicts_by_run(
        &self,
    ) -> Result<std::collections::HashMap<String, String>, StoreError> {
        use sqlx::Row;
        let rows = sqlx::query("SELECT id, judge_verdicts_json FROM runs")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id: Option<String> = row.try_get("id").ok().flatten();
                let json: Option<String> = row.try_get("judge_verdicts_json").ok().flatten();
                id.map(|id| (id, json.unwrap_or_else(|| "[]".to_owned())))
            })
            .collect())
    }

    pub async fn insert_lane(
        &self,
        run_id: &str,
        idx: i64,
        variant_json: &str,
    ) -> Result<Lane, StoreError> {
        sqlx::query!(
            "INSERT INTO lanes (run_id, idx, variant_json, state) VALUES (?, ?, ?, ?)",
            run_id,
            idx,
            variant_json,
            "queued"
        )
        .execute(&self.pool)
        .await?;
        self.get_lane(run_id, idx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("{run_id}/{idx}")))
    }

    pub async fn get_lane(&self, run_id: &str, idx: i64) -> Result<Option<Lane>, StoreError> {
        let row = sqlx::query!(
            "SELECT run_id, idx, variant_json, sprite_name, impl_url, state, revisions, self_heal_attempts, impl_model, impl_summary, impl_files, impl_started_at, impl_deadline, val_model, val_verdict, val_summary, val_quality, val_started_at, val_deadline, val_report_json, tarball_path, tokei_json, screenshot_path, screenshot_state, local_path, console_tail, cost_usd, error FROM lanes WHERE run_id = ? AND idx = ?",
            run_id,
            idx
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| lane_from_query_row!(row)))
    }

    pub async fn list_lanes(&self, run_id: &str) -> Result<Vec<Lane>, StoreError> {
        let rows = sqlx::query!(
            "SELECT run_id, idx, variant_json, sprite_name, impl_url, state, revisions, self_heal_attempts, impl_model, impl_summary, impl_files, impl_started_at, impl_deadline, val_model, val_verdict, val_summary, val_quality, val_started_at, val_deadline, val_report_json, tarball_path, tokei_json, screenshot_path, screenshot_state, local_path, console_tail, cost_usd, error FROM lanes WHERE run_id = ? ORDER BY idx ASC",
            run_id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| lane_from_query_row!(row))
            .collect())
    }

    pub async fn update_lane_state(
        &self,
        run_id: &str,
        idx: i64,
        state: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET state = ? WHERE run_id = ? AND idx = ?",
            state,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    // Arguments mirror the lane columns of a single UPDATE; a parameter
    // struct would not reduce coupling, only re-pack the same values.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_impl(
        &self,
        run_id: &str,
        idx: i64,
        local_path: Option<&str>,
        model: &str,
        started_at: i64,
        deadline: i64,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET local_path = COALESCE(?, local_path), impl_model = ?, impl_started_at = ?, impl_deadline = ? WHERE run_id = ? AND idx = ?",
            local_path,
            model,
            started_at,
            deadline,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    pub async fn finish_impl(
        &self,
        run_id: &str,
        idx: i64,
        summary: &str,
        files: i64,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET impl_summary = ?, impl_files = ? WHERE run_id = ? AND idx = ?",
            summary,
            files,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    pub async fn start_validation(
        &self,
        run_id: &str,
        idx: i64,
        model: &str,
        started_at: i64,
        deadline: i64,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET val_model = ?, val_started_at = ?, val_deadline = ? WHERE run_id = ? AND idx = ?",
            model,
            started_at,
            deadline,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    pub async fn finish_validation(
        &self,
        run_id: &str,
        idx: i64,
        verdict: &str,
        summary: &str,
        quality: f64,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET val_verdict = ?, val_summary = ?, val_quality = ? WHERE run_id = ? AND idx = ?",
            verdict,
            summary,
            quality,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    // See start_impl above: arguments mirror the lane columns of one UPDATE.
    /// Review F1: the screenshot columns are deliberately absent — the serial
    /// queue owns them, and a `set_artifacts` write at implementer completion
    /// must never clobber a render it persisted earlier in the session (the
    /// in-memory cache would then say done while the DB said pending, leaving
    /// /thumb 404ing until restart). Screenshot state goes through
    /// `set_screenshot_state` only.
    pub async fn set_artifacts(
        &self,
        run_id: &str,
        idx: i64,
        tarball_path: &str,
        tokei_json: &str,
        console_tail: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET tarball_path = ?, tokei_json = ?, console_tail = ? WHERE run_id = ? AND idx = ?",
            tarball_path,
            tokei_json,
            console_tail,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    pub async fn set_screenshot_state(
        &self,
        run_id: &str,
        idx: i64,
        screenshot_state: &str,
        screenshot_path: Option<&str>,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET screenshot_state = ?, screenshot_path = COALESCE(?, screenshot_path) WHERE run_id = ? AND idx = ?",
            screenshot_state,
            screenshot_path,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    pub async fn set_lane_console_tail(
        &self,
        run_id: &str,
        idx: i64,
        console_tail: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET console_tail = ? WHERE run_id = ? AND idx = ?",
            console_tail,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    /// Squadron Lab: persist the lane's on-disk copy of the target folder
    /// (`$SQUADRON_DATA/runs/<run_id>/lanes/<n>/`). `None` clears the path
    /// (self-heal re-runs re-snapshot from a fresh copy).
    pub async fn set_lane_local_path(
        &self,
        run_id: &str,
        idx: i64,
        local_path: Option<&str>,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET local_path = ? WHERE run_id = ? AND idx = ?",
            local_path,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    /// Squadron Lab: the lane's local site URL (127.0.0.1:<lane port> once
    /// the lane-server lifecycle lands; None clears it). Raw query: the
    /// offline-cache regeneration for one optional setter is not worth it.
    pub async fn set_lane_impl_url(
        &self,
        run_id: &str,
        idx: i64,
        url: Option<&str>,
    ) -> Result<(), StoreError> {
        let result = sqlx::query("UPDATE lanes SET impl_url = ? WHERE run_id = ? AND idx = ?")
            .bind(url)
            .bind(run_id)
            .bind(idx)
            .execute(&self.pool)
            .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    // --- Squadron Lab: config key-value table (settings panel) ------------

    /// Write one config key (upsert). Used by the settings panel; `api_key` is
    /// a secret and must never be logged by callers.
    pub async fn set_config(&self, key: &str, value: &str) -> Result<(), StoreError> {
        sqlx::query!(
            "INSERT INTO config (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            key,
            value
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Read one config key (None when unset).
    pub async fn get_config(&self, key: &str) -> Result<Option<String>, StoreError> {
        let row = sqlx::query!("SELECT value FROM config WHERE key = ?", key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| row.value))
    }

    /// The full config map (the settings panel pre-fills from it). Runtime
    /// (macro-free) query on purpose: trivial shape, no offline-cache entry
    /// needed (see `set_run_n_lanes`).
    pub async fn get_all_config(
        &self,
    ) -> Result<std::collections::HashMap<String, String>, StoreError> {
        use sqlx::Row;
        let rows = sqlx::query("SELECT key, value FROM config")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let key: Option<String> = row.try_get("key").ok().flatten();
                let value: Option<String> = row.try_get("value").ok().flatten();
                key.map(|key| (key, value.unwrap_or_default()))
            })
            .collect())
    }

    pub async fn set_lane_error(
        &self,
        run_id: &str,
        idx: i64,
        error: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET error = ? WHERE run_id = ? AND idx = ?",
            error,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    pub async fn set_lane_revisions(
        &self,
        run_id: &str,
        idx: i64,
        revisions: i64,
    ) -> Result<(), StoreError> {
        let result = sqlx::query("UPDATE lanes SET revisions = ? WHERE run_id = ? AND idx = ?")
            .bind(revisions)
            .bind(run_id)
            .bind(idx)
            .execute(&self.pool)
            .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    pub async fn increment_lane_revisions(&self, run_id: &str, idx: i64) -> Result<(), StoreError> {
        let result =
            sqlx::query("UPDATE lanes SET revisions = revisions + 1 WHERE run_id = ? AND idx = ?")
                .bind(run_id)
                .bind(idx)
                .execute(&self.pool)
                .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    /// Track B (self-heal): count a self-heal re-run — the pipeline increments
    /// once per fresh-sprite recovery attempt (the column defaults to 0; the
    /// migration is `20261204000000_lanes_self_heal.sql`). Runtime query on
    /// purpose (no offline-cache entry needed; same pattern as
    /// `increment_lane_revisions`).
    pub async fn increment_lane_self_heals(
        &self,
        run_id: &str,
        idx: i64,
    ) -> Result<(), StoreError> {
        let result = sqlx::query(
            "UPDATE lanes SET self_heal_attempts = self_heal_attempts + 1 WHERE run_id = ? AND idx = ?",
        )
        .bind(run_id)
        .bind(idx)
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    /// Add a cost delta and append the matching `cost` lane event in one
    /// transaction, so the sparkline series can never miss an update.
    pub async fn add_lane_cost(
        &self,
        run_id: &str,
        idx: i64,
        delta: f64,
    ) -> Result<(), StoreError> {
        // BEGIN IMMEDIATE takes the write lock up front: a deferred transaction
        // upgrades from a shared read lock and can deadlock, surfacing as
        // SQLITE_BUSY (code 5) under concurrent writers. Same for both txn paths.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query!(
            "UPDATE lanes SET cost_usd = COALESCE(cost_usd, 0) + ? WHERE run_id = ? AND idx = ?",
            delta,
            run_id,
            idx
        )
        .execute(&mut *tx)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)?;
        append_event_tx(&mut tx, run_id, idx, now_ms(), "cost", &delta.to_string()).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn set_validator_report(
        &self,
        run_id: &str,
        idx: i64,
        report_json: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query!(
            "UPDATE lanes SET val_report_json = ? WHERE run_id = ? AND idx = ?",
            report_json,
            run_id,
            idx
        )
        .execute(&self.pool)
        .await?;
        ensure_lane(result.rows_affected(), run_id, idx)
    }

    /// Append a lane event with a monotonic per-lane timestamp. The read of the
    /// current max and the insert happen inside one immediate transaction so
    /// concurrent publishers on the same lane cannot collide on the PK.
    pub async fn append_lane_event(
        &self,
        run_id: &str,
        lane_idx: i64,
        ts: i64,
        kind: &str,
        payload: &str,
    ) -> Result<i64, StoreError> {
        // BEGIN IMMEDIATE takes the write lock up front: a deferred transaction
        // upgrades from a shared read lock and can deadlock, surfacing as
        // SQLITE_BUSY (code 5) under concurrent writers. Same for both txn paths.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let assigned = append_event_tx(&mut tx, run_id, lane_idx, ts, kind, payload).await?;
        tx.commit().await?;
        Ok(assigned)
    }

    pub async fn list_lane_events(
        &self,
        run_id: &str,
        lane_idx: i64,
    ) -> Result<Vec<LaneEvent>, StoreError> {
        let rows = sqlx::query!(
            "SELECT run_id, lane_idx, ts, kind, payload FROM lane_events WHERE run_id = ? AND lane_idx = ? ORDER BY ts ASC",
            run_id,
            lane_idx
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| LaneEvent {
                run_id: row.run_id,
                lane_idx: row.lane_idx,
                ts: row.ts,
                kind: row.kind,
                payload: row.payload,
            })
            .collect())
    }

    /// Wave D progress probes: the newest lane event of one kind (`progress`)
    /// for a lane, if any. Runtime (macro-free) query on purpose (no
    /// offline-cache entry needed; see `set_run_n_lanes`).
    pub async fn latest_lane_event_of_kind(
        &self,
        run_id: &str,
        lane_idx: i64,
        kind: &str,
    ) -> Result<Option<LaneEvent>, StoreError> {
        use sqlx::Row;
        let row = sqlx::query(
            "SELECT run_id, lane_idx, ts, kind, payload FROM lane_events WHERE run_id = ? AND lane_idx = ? AND kind = ? ORDER BY ts DESC LIMIT 1",
        )
        .bind(run_id)
        .bind(lane_idx)
        .bind(kind)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| LaneEvent {
            run_id: row.try_get("run_id").unwrap_or_default(),
            lane_idx: row.try_get::<i64, _>("lane_idx").unwrap_or(0),
            ts: row.try_get::<i64, _>("ts").unwrap_or(0),
            kind: row.try_get("kind").unwrap_or_default(),
            payload: row.try_get("payload").unwrap_or_default(),
        }))
    }

    /// Track C: validator calibration across ALL judged runs, grouped by the
    /// validator model (`lanes.val_model`). For each model it reports how
    /// often the validator reported findings (non-empty bugs/security in the
    /// persisted report) on lanes that finally LOST the run versus lanes that
    /// WON — a well-calibrated validator flags losers, not winners. Uses only
    /// existing columns; the report shape is read tolerantly (legacy
    /// `{values: [...]}` reports count too) and an unparsable report falls
    /// back to the lane's `val_verdict = 'fail'`. Like the leaderboard, only
    /// runs with a terminal judged status (`judged`/`partial`/`promoted`)
    /// count — a legacy row with a winner but a non-terminal status is not a
    /// judged outcome.
    pub async fn validator_calibration(&self) -> Result<Vec<ValidatorCalibration>, StoreError> {
        use sqlx::Row;
        let rows = sqlx::query(
            "SELECT l.val_model AS val_model, l.idx AS idx, l.val_verdict AS val_verdict, l.val_report_json AS val_report_json, r.winner_lane AS winner_lane \
             FROM lanes l JOIN runs r ON r.id = l.run_id \
             WHERE l.val_model IS NOT NULL AND r.winner_lane IS NOT NULL \
               AND r.status IN ('judged', 'partial', 'promoted')",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut grouped: std::collections::BTreeMap<String, ValidatorCalibration> =
            std::collections::BTreeMap::new();
        for row in rows {
            let val_model: String = row
                .try_get::<Option<String>, _>("val_model")
                .ok()
                .flatten()
                .unwrap_or_default();
            if val_model.is_empty() {
                continue;
            }
            let idx: i64 = row.try_get("idx").unwrap_or(0);
            let winner_lane: Option<i64> = row.try_get("winner_lane").ok();
            let won = winner_lane == Some(idx);
            let findings = report_has_findings(
                row.try_get::<Option<String>, _>("val_report_json")
                    .ok()
                    .flatten()
                    .as_deref(),
                row.try_get::<Option<String>, _>("val_verdict")
                    .ok()
                    .flatten()
                    .as_deref(),
            );
            let entry = grouped
                .entry(val_model)
                .or_insert_with(|| ValidatorCalibration {
                    val_model: String::new(),
                    lanes: 0,
                    lost: 0,
                    flagged_lost: 0,
                    won: 0,
                    flagged_won: 0,
                });
            entry.lanes += 1;
            if won {
                entry.won += 1;
                if findings {
                    entry.flagged_won += 1;
                }
            } else {
                entry.lost += 1;
                if findings {
                    entry.flagged_lost += 1;
                }
            }
        }
        Ok(grouped
            .into_iter()
            .map(|(val_model, mut entry)| {
                entry.val_model = val_model;
                entry
            })
            .collect())
    }

    /// Track D: cross-run leaderboard, judged runs grouped by `runs.n_lanes`.
    /// Per group: run count, mean total cost, mean winner-lane quality,
    /// win-rate spread across the winners' implementer models, mean judge
    /// agreement rate (from the Track C verdicts column) and the self-heal
    /// recoveries of the group's surviving lanes. Runtime (macro-free)
    /// queries on purpose — the self-heal column is owned by another
    /// migration and must degrade to 0, not fail the page (same pattern as
    /// `latest_lane_event_of_kind`).
    pub async fn leaderboard(&self) -> Result<Vec<LeaderboardGroup>, StoreError> {
        use sqlx::Row;
        let rows = sqlx::query(
            "SELECT r.id AS run_id, r.n_lanes AS n_lanes, r.total_cost_usd AS total_cost, \
             r.judge_verdicts_json AS verdicts_json, r.winner_lane AS winner_lane, \
             w.val_quality AS winner_quality, w.impl_model AS winner_model \
             FROM runs r \
             LEFT JOIN lanes w ON w.run_id = r.id AND w.idx = r.winner_lane \
             WHERE r.winner_lane IS NOT NULL \
               AND r.status IN ('judged', 'partial', 'promoted') \
             ORDER BY r.created_at ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        let heals = self.self_heal_recoveries_by_run().await;
        let mut groups: std::collections::BTreeMap<i64, LeaderboardGroup> =
            std::collections::BTreeMap::new();
        for row in rows {
            let n_lanes: i64 = row.try_get("n_lanes").unwrap_or(0);
            let run_id: String = row.try_get("run_id").unwrap_or_default();
            let winner_lane: Option<i64> = row.try_get("winner_lane").ok();
            let entry = groups.entry(n_lanes).or_insert_with(|| LeaderboardGroup {
                n_lanes,
                runs: 0,
                mean_cost: None,
                mean_quality: None,
                win_rate_spread: None,
                mean_agreement: None,
                self_heals: 0,
                cost_sum: 0.0,
                cost_n: 0,
                quality_sum: 0.0,
                quality_n: 0,
                agreement_sum: 0.0,
                agreement_n: 0,
                model_wins: std::collections::BTreeMap::new(),
            });
            entry.runs += 1;
            if let Ok(Some(cost)) = row.try_get::<Option<f64>, _>("total_cost") {
                entry.cost_sum += cost;
                entry.cost_n += 1;
            }
            if let Ok(Some(quality)) = row.try_get::<Option<f64>, _>("winner_quality") {
                entry.quality_sum += quality;
                entry.quality_n += 1;
            }
            if let Ok(Some(json)) = row.try_get::<Option<String>, _>("verdicts_json") {
                if let Some(rate) = judge_agreement(&parse_judge_verdicts(&json), winner_lane) {
                    entry.agreement_sum += rate;
                    entry.agreement_n += 1;
                }
            }
            if let Ok(Some(model)) = row.try_get::<Option<String>, _>("winner_model") {
                *entry.model_wins.entry(model).or_insert(0) += 1;
            }
            entry.self_heals += heals.get(&run_id).copied().unwrap_or(0);
        }
        Ok(groups
            .into_values()
            .map(|mut group| {
                group.mean_cost = (group.cost_n > 0).then(|| group.cost_sum / group.cost_n as f64);
                group.mean_quality =
                    (group.quality_n > 0).then(|| group.quality_sum / group.quality_n as f64);
                group.mean_agreement =
                    (group.agreement_n > 0).then(|| group.agreement_sum / group.agreement_n as f64);
                // Win-rate spread: how unevenly the group's wins fall across
                // the winners' implementer models (max share minus min share).
                // The denominator is the count of runs with a KNOWN winner
                // model — a run whose winner lane lacks impl_model (legacy
                // rows) would otherwise shrink every share and fake a spread
                // out of the missing data. Fewer than two distinct known
                // models means nothing to spread.
                group.win_rate_spread = if group.model_wins.len() >= 2 {
                    let known_wins: usize = group.model_wins.values().sum();
                    let shares = group
                        .model_wins
                        .values()
                        .map(|wins| *wins as f64 / known_wins as f64);
                    let max = shares.clone().fold(f64::MIN, f64::max);
                    let min = shares.fold(f64::MAX, f64::min);
                    Some(max - min)
                } else {
                    None
                };
                group
            })
            .collect())
    }

    /// Track D: self-heal recoveries per run — the sum of surviving lanes'
    /// `self_heal_attempts`. The column is owned by the lane self-heal
    /// migration; on stores where it has not landed yet the aggregate
    /// degrades to "no recoveries" instead of failing the leaderboard.
    async fn self_heal_recoveries_by_run(&self) -> std::collections::BTreeMap<String, i64> {
        use sqlx::Row;
        let Ok(rows) = sqlx::query(
            "SELECT run_id, SUM(self_heal_attempts) AS heals FROM lanes \
             WHERE state = 'validated' GROUP BY run_id",
        )
        .fetch_all(&self.pool)
        .await
        else {
            return std::collections::BTreeMap::new();
        };
        rows.into_iter()
            .filter_map(|row| {
                let run_id: Option<String> = row.try_get("run_id").ok().flatten();
                let heals: Option<i64> = row.try_get("heals").ok().flatten();
                run_id.map(|run_id| (run_id, heals.unwrap_or(0)))
            })
            .collect()
    }
}

/// Track C: per-validator-model calibration aggregate over judged runs.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatorCalibration {
    pub val_model: String,
    /// Lanes validated by this model in judged runs.
    pub lanes: i64,
    /// Lanes that finally lost, and how many of them the validator flagged.
    pub lost: i64,
    pub flagged_lost: i64,
    /// Lanes that finally won, and how many of them the validator flagged.
    pub won: i64,
    pub flagged_won: i64,
}

/// Track D: judged runs grouped by agent count (`runs.n_lanes`), the
/// leaderboard row behind /leaderboard. Means are over the runs that carry
/// the value (None when no run in the group has it — never a fabricated 0).
#[derive(Debug, Clone, PartialEq)]
pub struct LeaderboardGroup {
    /// The group's agent count.
    pub n_lanes: i64,
    /// Judged runs in this group.
    pub runs: i64,
    /// Mean total cost across the runs that report one.
    pub mean_cost: Option<f64>,
    /// Mean winner-lane quality across the runs that report one.
    pub mean_quality: Option<f64>,
    /// Max minus min share of wins held by any implementer model; None when
    /// fewer than two distinct known models won in the group.
    pub win_rate_spread: Option<f64>,
    /// Mean judge agreement rate (Track C verdicts) over runs that have one.
    pub mean_agreement: Option<f64>,
    /// Sum of self-heal recoveries across the group's surviving lanes.
    pub self_heals: i64,
    // Accumulators used while aggregating; zeroed by the time callers see
    // the struct (kept private to the store module).
    cost_sum: f64,
    cost_n: i64,
    quality_sum: f64,
    quality_n: i64,
    agreement_sum: f64,
    agreement_n: i64,
    model_wins: std::collections::BTreeMap<String, usize>,
}

/// Track C: did this lane's validator report findings? A parsed report with
/// any non-empty bugs/security entry counts (legacy `{values: [...]}` shapes
/// too); an absent or unparsable report falls back to the lane's fail verdict.
fn report_has_findings(report_json: Option<&str>, verdict: Option<&str>) -> bool {
    if let Some(json) = report_json {
        if let Ok(report) = serde_json::from_str::<serde_json::Value>(json) {
            return json_arr_findings(&report, "bugs") || json_arr_findings(&report, "security");
        }
    }
    verdict == Some("fail")
}

/// Non-empty string entries in `key`'s array, accepting the legacy
/// `{"key": {"values": [...]}}` shape as well as a direct array.
fn json_arr_findings(report: &serde_json::Value, key: &str) -> bool {
    let node = match report.get(key) {
        Some(node) => node,
        None => return false,
    };
    let entries: Option<&[serde_json::Value]> = match node {
        serde_json::Value::Array(entries) => Some(entries.as_slice()),
        serde_json::Value::Object(obj) => obj
            .get("values")
            .and_then(serde_json::Value::as_array)
            .map(|vals| vals.as_slice()),
        _ => None,
    };
    entries.is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| !entry.as_str().map(str::trim).unwrap_or_default().is_empty())
    })
}

/// Track C: one parsed per-rep judge verdict entry. `winner` is the lane the
/// rep picked (None for a null/legacy entry); `rung` is the ladder rung that
/// served the rep (None for legacy integer-shaped entries, which predate
/// per-rep rungs and count toward every agreement rate).
#[derive(Debug, Clone, PartialEq)]
pub struct JudgeRepRecord {
    pub winner: Option<i64>,
    pub rung: Option<String>,
}

/// Track C: parse the persisted per-rep judge verdicts JSON. Entries are
/// either `{"winner": n, "rung": "..."}` objects (current shape) or plain
/// integers (legacy shape, rung unknown). Unparsable content yields an empty
/// slice (no agreement data).
pub fn parse_judge_verdicts(verdicts_json: &str) -> Vec<JudgeRepRecord> {
    serde_json::from_str::<Vec<serde_json::Value>>(verdicts_json)
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            if let Some(winner) = entry.as_i64() {
                JudgeRepRecord {
                    winner: Some(winner),
                    rung: None,
                }
            } else {
                JudgeRepRecord {
                    winner: entry.get("winner").and_then(serde_json::Value::as_i64),
                    rung: entry
                        .get("rung")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                }
            }
        })
        .collect()
}

/// Track C: agreement core — the rate of reps agreeing with the operative
/// winner over the ELIGIBLE reps, plus the eligible count for rendering.
/// Eligible = reps on the SAME rung as the operative verdict (the FIRST
/// gated rep); when the rung is unknown (legacy entries), all reps count.
/// None when no rep is eligible (nothing to agree on).
fn judge_agreement_core(
    verdicts: &[JudgeRepRecord],
    winner_lane: Option<i64>,
) -> Option<(f64, usize)> {
    // No operative winner ⇒ no agreement to report (never fabricate "n/n"
    // against a null winner).
    winner_lane?;
    let operative_rung = verdicts.first()?.rung.as_deref();
    let eligible: Vec<&JudgeRepRecord> = match operative_rung {
        Some(rung) => verdicts
            .iter()
            .filter(|v| v.rung.as_deref() == Some(rung))
            .collect(),
        None => verdicts.iter().collect(),
    };
    if eligible.is_empty() {
        return None;
    }
    let agree = eligible.iter().filter(|v| v.winner == winner_lane).count();
    Some((agree as f64 / eligible.len() as f64, eligible.len()))
}

/// Track C: agreement rate = reps on the operative rung agreeing with the
/// operative winner divided by the reps on that rung. None when no rep
/// gated (nothing to agree on).
pub fn judge_agreement(verdicts: &[JudgeRepRecord], winner_lane: Option<i64>) -> Option<f64> {
    judge_agreement_core(verdicts, winner_lane).map(|(rate, _)| rate)
}

/// Track C: render form of the agreement rate — "3/3" reps agreed, or empty
/// when there is no agreement data (never fabricated).
pub fn judge_agreement_label(verdicts_json: &str, winner_lane: Option<i64>) -> String {
    judge_agreement_parts(verdicts_json, winner_lane).0
}

/// Track C: agreement label plus the operative verdict's rung (the FIRST
/// gated rep's ladder rung), for rendering "3/3 (rung)" lines. Empty/None
/// when there is no agreement data (never fabricated).
pub fn judge_agreement_parts(
    verdicts_json: &str,
    winner_lane: Option<i64>,
) -> (String, Option<String>) {
    let verdicts = parse_judge_verdicts(verdicts_json);
    match judge_agreement_core(&verdicts, winner_lane) {
        Some((rate, total)) => {
            let agree = (rate * total as f64).round() as usize;
            (
                format!("{agree}/{total}"),
                verdicts.first().and_then(|v| v.rung.clone()),
            )
        }
        None => (String::new(), None),
    }
}

/// Insert a lane event inside an existing transaction, assigning the next
/// monotonic per-lane timestamp. Concurrent publishers serialize on the
/// immediate transaction, so the (run_id, lane_idx, ts) primary key can never
/// collide.
async fn append_event_tx(
    tx: &mut sqlx::SqliteConnection,
    run_id: &str,
    lane_idx: i64,
    ts: i64,
    kind: &str,
    payload: &str,
) -> Result<i64, StoreError> {
    let max = sqlx::query!(
        "SELECT COALESCE(MAX(ts), 0) AS max_ts FROM lane_events WHERE run_id = ? AND lane_idx = ?",
        run_id,
        lane_idx
    )
    .fetch_one(&mut *tx)
    .await?
    .max_ts;
    let assigned = ts.max(max + 1);
    sqlx::query!(
        "INSERT INTO lane_events (run_id, lane_idx, ts, kind, payload) VALUES (?, ?, ?, ?, ?)",
        run_id,
        lane_idx,
        assigned,
        kind,
        payload
    )
    .execute(&mut *tx)
    .await?;
    Ok(assigned)
}

/// Single shared wall-clock millisecond helper for the whole workspace
/// (pipelines, snapshots, and the store itself all stamp events with it).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn ensure(rows_affected: u64, id: &str) -> Result<(), StoreError> {
    if rows_affected == 0 {
        Err(StoreError::NotFound(id.to_owned()))
    } else {
        Ok(())
    }
}

fn ensure_lane(rows_affected: u64, run_id: &str, idx: i64) -> Result<(), StoreError> {
    ensure(rows_affected, &format!("{run_id}/{idx}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    async fn store() -> Store {
        let s = Store::connect_in_memory().await.unwrap();
        s.migrate().await.unwrap();
        s
    }

    /// Squadron Lab: the config key-value table round-trips through upsert —
    /// the settings panel writes, the app reads; re-saving a key replaces it.
    #[tokio::test]
    async fn config_kv_round_trips_and_upserts() {
        let s = store().await;
        assert_eq!(s.get_config("base_url").await.unwrap(), None);
        s.set_config("base_url", "http://127.0.0.1:9/v1")
            .await
            .unwrap();
        assert_eq!(
            s.get_config("base_url").await.unwrap().as_deref(),
            Some("http://127.0.0.1:9/v1")
        );
        s.set_config("base_url", "http://127.0.0.1:10/v1")
            .await
            .unwrap();
        assert_eq!(
            s.get_config("base_url").await.unwrap().as_deref(),
            Some("http://127.0.0.1:10/v1")
        );
        s.set_config("api_key", "secret").await.unwrap();
        s.set_config("model", "glm-5.3-flash").await.unwrap();
        let all = s.get_all_config().await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all.get("model").map(String::as_str), Some("glm-5.3-flash"));
        assert_eq!(all.get("api_key").map(String::as_str), Some("secret"));
    }

    /// Squadron Lab chains: a chained run carries base_run_id/chain_id; plain
    /// runs are chain roots (both NULL).
    #[tokio::test]
    async fn chained_run_carries_chain_linkage() {
        let s = store().await;
        let parent = s.create_run("parent goal", 1, 0).await.unwrap();
        let chained = s
            .create_chained_run("follow-up goal", 2, 1, &parent.id, "chain-1")
            .await
            .unwrap();
        assert_eq!(chained.base_run_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(chained.chain_id.as_deref(), Some("chain-1"));
        let root = s.get_run(&parent.id).await.unwrap().unwrap();
        assert!(root.base_run_id.is_none() && root.chain_id.is_none());
        // The queue scan carries the linkage too.
        let queued = s.list_queued_runs().await.unwrap();
        assert!(queued
            .iter()
            .any(|r| r.id == chained.id && r.base_run_id.as_deref() == Some(parent.id.as_str())));
    }

    /// Squadron Lab: lane local paths persist (the lane's copy of the target
    /// folder under the data root).
    #[tokio::test]
    async fn lane_local_path_round_trips() {
        let s = store().await;
        let run = s.create_run("goal", 1, 0).await.unwrap();
        s.insert_lane(&run.id, 0, "{}").await.unwrap();
        assert_eq!(
            s.get_lane(&run.id, 0).await.unwrap().unwrap().local_path,
            None
        );
        s.set_lane_local_path(&run.id, 0, Some("/data/runs/r1/lanes/0"))
            .await
            .unwrap();
        assert_eq!(
            s.get_lane(&run.id, 0)
                .await
                .unwrap()
                .unwrap()
                .local_path
                .as_deref(),
            Some("/data/runs/r1/lanes/0")
        );
        assert_eq!(
            s.list_lanes(&run.id).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("/data/runs/r1/lanes/0")
        );
        // None clears the path (self-heal re-runs re-snapshot).
        s.set_lane_local_path(&run.id, 0, None).await.unwrap();
        assert_eq!(
            s.get_lane(&run.id, 0).await.unwrap().unwrap().local_path,
            None
        );
    }

    /// Squadron Lab: the lane's local site URL persists (the screenshot
    /// requeue and later the lane-server lifecycle key off it).
    #[tokio::test]
    async fn lane_impl_url_round_trips() {
        let s = store().await;
        let run = s.create_run("goal", 1, 0).await.unwrap();
        s.insert_lane(&run.id, 0, "{}").await.unwrap();
        assert_eq!(
            s.get_lane(&run.id, 0).await.unwrap().unwrap().impl_url,
            None
        );
        s.set_lane_impl_url(&run.id, 0, Some("http://127.0.0.1:8081/"))
            .await
            .unwrap();
        assert_eq!(
            s.get_lane(&run.id, 0)
                .await
                .unwrap()
                .unwrap()
                .impl_url
                .as_deref(),
            Some("http://127.0.0.1:8081/")
        );
        s.set_lane_impl_url(&run.id, 0, None).await.unwrap();
        assert_eq!(
            s.get_lane(&run.id, 0).await.unwrap().unwrap().impl_url,
            None
        );
    }
}
