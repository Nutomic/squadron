#![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

use store::{is_valid_run_id, new_run_id, Store, StoreError};

#[tokio::test]
async fn run_lifecycle_persists_and_lists() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run = store
        .create_run("build a game", 3, 1_700_000_000_000)
        .await
        .unwrap();
    assert!(is_valid_run_id(&run.id));
    assert_eq!(run.status, "queued");
    assert_eq!(run.n_lanes, 3);

    let fetched = store.get_run(&run.id).await.unwrap().unwrap();
    assert_eq!(fetched, run);
    assert_eq!(store.list_runs().await.unwrap().len(), 1);
    assert!(store.get_run("missing").await.unwrap().is_none());

    store.update_run_status(&run.id, "running").await.unwrap();
    store
        .finish_run(
            &run.id,
            "judged",
            "Bold. Playable.",
            2,
            Some(1.25),
            1_700_000_100_000,
        )
        .await
        .unwrap();
    let fetched = store.get_run(&run.id).await.unwrap().unwrap();
    assert_eq!(fetched.status, "judged");
    assert_eq!(fetched.judge_verdict.as_deref(), Some("Bold. Playable."));
    assert_eq!(fetched.winner_lane, Some(2));
    assert_eq!(fetched.total_cost_usd, Some(1.25));
    assert_eq!(fetched.finished_at, Some(1_700_000_100_000));
    // R3-A #5: an unknown total persists NULL and reads back None.
    store
        .finish_run(
            &run.id,
            "judged",
            "Bold. Playable.",
            2,
            None,
            1_700_000_100_000,
        )
        .await
        .unwrap();
    let fetched = store.get_run(&run.id).await.unwrap().unwrap();
    assert_eq!(fetched.total_cost_usd, None);
    assert!(matches!(
        store.update_run_status("missing", "running").await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn lanes_store_all_pipeline_fields() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run = store.create_run("brief", 2, 100).await.unwrap();
    let lane = store
        .insert_lane(&run.id, 0, "{\"angle\":\"retro\"}")
        .await
        .unwrap();
    assert_eq!(lane.state, "queued");
    assert_eq!(lane.screenshot_state.as_deref(), Some("pending"));

    store
        .update_lane_state(&run.id, 0, "running")
        .await
        .unwrap();
    store
        .start_impl(
            &run.id,
            0,
            "squadron-abc-impl-0",
            "https://squadron-abc-impl-0.sprites.app",
            "glm-5.3-flash",
            200,
            200 + 3_600_000,
        )
        .await
        .unwrap();
    store
        .finish_impl(&run.id, 0, "built a game", 7)
        .await
        .unwrap();
    store
        .start_validation(&run.id, 0, "deepseek-v4.1-flash", 300, 300 + 1_800_000)
        .await
        .unwrap();
    store
        .finish_validation(&run.id, 0, "pass", "detailed report", 91.5)
        .await
        .unwrap();
    store
        .set_artifacts(
            &run.id,
            0,
            "/data/lane0.tar.gz",
            "{\"files\":7,\"loc\":321}",
            "last console line",
        )
        .await
        .unwrap();
    store
        .set_screenshot_state(&run.id, 0, "done", Some("/data/lane0.png"))
        .await
        .unwrap();
    store.add_lane_cost(&run.id, 0, 0.1).await.unwrap();
    store.add_lane_cost(&run.id, 0, 0.2).await.unwrap();

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.state, "running");
    assert_eq!(lane.revisions, 0);
    store.set_lane_revisions(&run.id, 0, 2).await.unwrap();
    store.increment_lane_revisions(&run.id, 0).await.unwrap();
    assert_eq!(
        store.get_lane(&run.id, 0).await.unwrap().unwrap().revisions,
        3
    );
    assert_eq!(lane.sprite_name.as_deref(), Some("squadron-abc-impl-0"));
    assert_eq!(lane.impl_model.as_deref(), Some("glm-5.3-flash"));
    assert_eq!(lane.impl_files, Some(7));
    assert_eq!(lane.impl_deadline, Some(200 + 3_600_000));
    assert_eq!(lane.val_verdict.as_deref(), Some("pass"));
    assert_eq!(lane.val_quality, Some(91.5));
    assert_eq!(lane.screenshot_state.as_deref(), Some("done"));
    assert_eq!(lane.console_tail.as_deref(), Some("last console line"));
    assert_eq!(lane.cost_usd, Some(0.30000000000000004));

    assert_eq!(store.list_lanes(&run.id).await.unwrap().len(), 1);
    store.set_lane_error(&run.id, 0, "timeout").await.unwrap();
    assert_eq!(
        store
            .get_lane(&run.id, 0)
            .await
            .unwrap()
            .unwrap()
            .error
            .as_deref(),
        Some("timeout")
    );
    assert!(matches!(
        store.update_lane_state(&run.id, 9, "failed").await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn lane_events_are_monotonic_and_auditable() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run = store.create_run("brief", 1, 100).await.unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();

    let ts1 = store
        .append_lane_event(&run.id, 0, 500, "state", "running")
        .await
        .unwrap();
    let ts2 = store
        .append_lane_event(&run.id, 0, 500, "log", "started")
        .await
        .unwrap();
    assert!(ts2 > ts1);
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, "state");
    assert_eq!(events[1].payload, "started");
    assert_eq!(events[1].lane_idx, 0);
}

/// Review F1 regression: `set_artifacts` at implementer completion must not
/// overwrite a screenshot the serial queue already rendered+persisted during
/// the long impl session — screenshot_path/state stay untouched in the DB.
#[tokio::test]
async fn set_artifacts_never_clobbers_screenshot_state() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run = store.create_run("brief", 1, 100).await.unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();

    // The queue rendered and persisted a screenshot while impl was running.
    store
        .set_screenshot_state(&run.id, 0, "done", Some("/data/run/lane-0.png"))
        .await
        .unwrap();

    // Implementer completion writes its artifacts with no screenshot info.
    store
        .set_artifacts(&run.id, 0, "/data/run/lane0.tar.gz", "{}", "tail")
        .await
        .unwrap();

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.screenshot_state.as_deref(), Some("done"));
    assert_eq!(
        lane.screenshot_path.as_deref(),
        Some("/data/run/lane-0.png")
    );
    // The artifact columns did land.
    assert_eq!(lane.tarball_path.as_deref(), Some("/data/run/lane0.tar.gz"));
    assert_eq!(lane.console_tail.as_deref(), Some("tail"));
}

#[test]
fn generated_ids_are_distinct() {
    assert_ne!(new_run_id(), new_run_id());
}

/// Wave A: the judge's brief_fulfillment verdict round-trips through the runs
/// table, and reads back as None for runs that never had one set.
#[tokio::test]
async fn judge_brief_fulfillment_round_trips() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run = store.create_run("brief", 1, 100).await.unwrap();

    // No fulfillment recorded yet.
    assert_eq!(
        store.get_judge_brief_fulfillment(&run.id).await.unwrap(),
        None
    );

    let json = r#"{"state":"fulfilled","evidence":"winner's site extract shows the requested arcade loop"}"#;
    store
        .set_judge_brief_fulfillment(&run.id, json)
        .await
        .unwrap();
    assert_eq!(
        store.get_judge_brief_fulfillment(&run.id).await.unwrap(),
        Some(json.to_owned())
    );

    // Unknown run id: no row -> None (not an error).
    assert_eq!(
        store
            .get_judge_brief_fulfillment("does-not-exist")
            .await
            .unwrap(),
        None
    );
}

/// Wave B: decomposition decides the lane count after run creation;
/// set_run_n_lanes persists it and rejects unknown ids.
#[tokio::test]
async fn set_run_n_lanes_updates_the_run_row() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run = store.create_run("brief", 3, 100).await.unwrap();
    store.set_run_n_lanes(&run.id, 6).await.unwrap();
    let updated = store.get_run(&run.id).await.unwrap().unwrap();
    assert_eq!(updated.n_lanes, 6);
    assert!(store.set_run_n_lanes("missing-run", 6).await.is_err());
}

/// Track C: the per-rep judge verdicts JSON round-trips, and the agreement
/// math counts reps on the OPERATIVE verdict's rung agreeing with the
/// operative winner (legacy integer entries count everywhere; null winners
/// allowed; empty/no data yields no rate — never fabricated).
#[tokio::test]
async fn judge_verdicts_roundtrip_and_agreement_math() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run = store.create_run("brief", 2, 100).await.unwrap();

    // Column default: empty array, no agreement data.
    assert_eq!(
        store.get_run_judge_verdicts(&run.id).await.unwrap(),
        Some("[]".to_owned())
    );
    assert_eq!(store::judge_agreement_label("[]", Some(0)), String::new());

    store
        .set_run_judge_verdicts(&run.id, "[0, 0, 1]")
        .await
        .unwrap();
    assert_eq!(
        store
            .get_run_judge_verdicts(&run.id)
            .await
            .unwrap()
            .as_deref(),
        Some("[0, 0, 1]")
    );
    // Legacy integer entries: rung unknown, every rep counts.
    let verdicts = store::parse_judge_verdicts("[0, 0, 1]");
    assert_eq!(
        verdicts,
        vec![
            store::JudgeRepRecord {
                winner: Some(0),
                rung: None
            },
            store::JudgeRepRecord {
                winner: Some(0),
                rung: None
            },
            store::JudgeRepRecord {
                winner: Some(1),
                rung: None
            }
        ]
    );
    assert_eq!(store::judge_agreement(&verdicts, Some(0)), Some(2.0 / 3.0));
    assert_eq!(store::judge_agreement(&verdicts, Some(1)), Some(1.0 / 3.0));
    assert_eq!(
        store::judge_agreement_label("[0, 0, 1]", Some(0)),
        "2/3".to_owned()
    );

    // Current shape: {winner, rung} objects. Only reps on the operative
    // (FIRST gated rep's) rung count — a text-only retry disagrees with a
    // different judge, not with the operative one.
    let mixed = r#"[
        {"winner":0,"rung":"glm-5.3-flash+images"},
        {"winner":1,"rung":"deepseek-v4.1-flash text-only"},
        {"winner":1,"rung":"deepseek-v4.1-flash text-only"}
    ]"#;
    let parsed = store::parse_judge_verdicts(mixed);
    assert_eq!(
        parsed,
        vec![
            store::JudgeRepRecord {
                winner: Some(0),
                rung: Some("glm-5.3-flash+images".to_owned())
            },
            store::JudgeRepRecord {
                winner: Some(1),
                rung: Some("deepseek-v4.1-flash text-only".to_owned())
            },
            store::JudgeRepRecord {
                winner: Some(1),
                rung: Some("deepseek-v4.1-flash text-only".to_owned())
            }
        ]
    );
    assert_eq!(
        store::judge_agreement(&parsed, Some(0)),
        Some(1.0),
        "only the operative rung's rep counts"
    );
    assert_eq!(
        store::judge_agreement(&parsed, Some(1)),
        Some(0.0),
        "the operative rung's rep disagrees with lane 1"
    );
    assert_eq!(
        store::judge_agreement_parts(mixed, Some(0)),
        ("1/1".to_owned(), Some("glm-5.3-flash+images".to_owned())),
        "label carries the operative rung for the gallery line"
    );

    // Null winners are legal entries, but a run WITHOUT an operative winner
    // has nothing to agree on: no rate, no label (never fabricated "n/n").
    let with_null = store::parse_judge_verdicts("[null, 0]");
    assert_eq!(
        with_null,
        vec![
            store::JudgeRepRecord {
                winner: None,
                rung: None
            },
            store::JudgeRepRecord {
                winner: Some(0),
                rung: None
            }
        ]
    );
    assert_eq!(store::judge_agreement(&with_null, Some(0)), Some(0.5));
    assert!(
        store::judge_agreement(&with_null, None).is_none(),
        "no operative winner: no agreement to report"
    );
    assert_eq!(
        store::judge_agreement_label("[null, null]", None),
        String::new(),
        "null winner + null reps renders as missing data"
    );
    // Unparsable content degrades to no data.
    assert!(store::parse_judge_verdicts("not json").is_empty());
    assert!(store::judge_agreement(&[], Some(0)).is_none());
    assert_eq!(
        store::judge_agreement_label("garbage", Some(0)),
        String::new()
    );
    // Unknown run id is a NotFound, not a silent success.
    assert!(store
        .set_run_judge_verdicts("missing-run", "[]")
        .await
        .is_err());
}

/// F39: the batched judge-verdicts read maps every run id to its own per-rep
/// verdicts JSON in ONE query (the /runs table's N+1 replacement). Runs with
/// no persisted verdicts map to the column default '[]'.
#[tokio::test]
async fn judge_verdicts_batch_maps_every_run() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run_a = store.create_run("brief a", 2, 100).await.unwrap();
    let run_b = store.create_run("brief b", 2, 150).await.unwrap();
    store
        .set_run_judge_verdicts(&run_a.id, r#"[{"winner":0,"rung":"glm-5.3-flash+images"}]"#)
        .await
        .unwrap();
    store
        .set_run_judge_verdicts(&run_b.id, "[1, 1]")
        .await
        .unwrap();

    let map = store.judge_verdicts_by_run().await.unwrap();
    assert_eq!(map.len(), 2, "one entry per run, one query total");
    assert_eq!(
        map.get(&run_a.id).map(String::as_str),
        Some(r#"[{"winner":0,"rung":"glm-5.3-flash+images"}]"#),
        "per-run verdicts stay mapped to their own run"
    );
    assert_eq!(map.get(&run_b.id).map(String::as_str), Some("[1, 1]"));
    assert!(!map.contains_key("missing-run"));
}

/// Track C: validator calibration aggregates judged runs' lanes by
/// validator model — findings (non-empty bugs/security in the persisted
/// report; legacy shapes tolerated; fail verdict as fallback) cross-tabbed
/// against the lane's final outcome (lost/won via runs.winner_lane).
#[tokio::test]
async fn validator_calibration_flags_losers_not_winners() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let run = store.create_run("brief", 3, 100).await.unwrap();
    for idx in 0..3 {
        store.insert_lane(&run.id, idx, "{}").await.unwrap();
        store
            .start_validation(&run.id, idx, "deepseek-v4.1-flash", 1, 2)
            .await
            .unwrap();
        store
            .finish_validation(&run.id, idx, "pass", "summary", 80.0)
            .await
            .unwrap();
    }
    // Lane 0: clean report on the winner. Lane 1: bugs reported on a loser.
    // Lane 2: unparsable report, fail verdict (counts via fallback).
    store
        .set_validator_report(
            &run.id,
            0,
            r#"{"verdict":"pass","features":["a"],"bugs":[],"security":[],"quality_score":90.0,"summary":"s"}"#,
        )
        .await
        .unwrap();
    store
        .set_validator_report(
            &run.id,
            1,
            r#"{"verdict":"pass","features":[],"bugs":["button dead"],"security":[],"quality_score":40.0,"summary":"s"}"#,
        )
        .await
        .unwrap();
    store
        .set_validator_report(&run.id, 2, "not json at all")
        .await
        .unwrap();
    store
        .finish_validation(&run.id, 2, "fail", "summary", 10.0)
        .await
        .unwrap();
    store
        .finish_run(&run.id, "judged", "Winner.", 0, Some(1.0), 200)
        .await
        .unwrap();

    let calib = store.validator_calibration().await.unwrap();
    assert_eq!(calib.len(), 1);
    let c = &calib[0];
    assert_eq!(c.val_model, "deepseek-v4.1-flash");
    assert_eq!(c.lanes, 3);
    assert_eq!(
        (c.lost, c.flagged_lost),
        (2, 2),
        "bug report + fail verdict"
    );
    assert_eq!((c.won, c.flagged_won), (1, 0), "winner stayed unflagged");

    // Legacy {values: [...]} report shape also counts as findings, and
    // non-judged runs (no winner) are excluded.
    let run2 = store.create_run("brief2", 2, 300).await.unwrap();
    store.insert_lane(&run2.id, 0, "{}").await.unwrap();
    store
        .start_validation(&run2.id, 0, "glm-5.3-flash", 1, 2)
        .await
        .unwrap();
    store
        .finish_validation(&run2.id, 0, "pass", "summary", 70.0)
        .await
        .unwrap();
    store
        .set_validator_report(
            &run2.id,
            0,
            r#"{"verdict":"pass","bugs":{"values":["x broken"]},"security":{"values":[]}}"#,
        )
        .await
        .unwrap();
    store
        .finish_run(&run2.id, "judged", "Winner.", 0, None, 400)
        .await
        .unwrap();
    let calib = store.validator_calibration().await.unwrap();
    assert_eq!(calib.len(), 2);
    let glm = calib
        .iter()
        .find(|c| c.val_model == "glm-5.3-flash")
        .unwrap();
    // The legacy-shape lane here is run2's winner (idx 0, winner_lane 0): the
    // legacy `{values: [...]}` bugs entry still counts as findings, flagged on
    // the won side.
    assert_eq!((glm.lanes, glm.won, glm.flagged_won), (1, 1, 1));
}

/// F40: calibration counts only TERMINAL judged runs (judged/partial/
/// promoted), like the leaderboard — a legacy row that carries a winner but
/// a non-terminal status is not a judged outcome.
#[tokio::test]
async fn validator_calibration_excludes_non_judged_status() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    // A run row with a winner_lane but status 'running' (legacy/crash state).
    let run = store.create_run("brief", 1, 100).await.unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .start_validation(&run.id, 0, "deepseek-v4.1-flash", 1, 2)
        .await
        .unwrap();
    store
        .finish_validation(&run.id, 0, "pass", "summary", 80.0)
        .await
        .unwrap();
    store
        .finish_run(&run.id, "running", "Winner.", 0, Some(1.0), 200)
        .await
        .unwrap();

    let calib = store.validator_calibration().await.unwrap();
    assert!(
        calib.is_empty(),
        "a non-terminal run must not feed the calibration: {calib:?}"
    );

    // The same run judged: it counts.
    store
        .finish_run(&run.id, "judged", "Winner.", 0, Some(1.0), 300)
        .await
        .unwrap();
    let calib = store.validator_calibration().await.unwrap();
    assert_eq!(calib.len(), 1);
    assert_eq!(calib[0].val_model, "deepseek-v4.1-flash");
    assert_eq!(calib[0].lanes, 1);
}

/// F40: the index migration landed — the calibration/leaderboard hot-path
/// indexes exist on the migrated schema.
#[tokio::test]
async fn judge_index_migration_creates_indexes() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    use sqlx::Row;
    for index in ["idx_lanes_val_model", "idx_runs_status_winner"] {
        let row = sqlx::query("SELECT name FROM sqlite_master WHERE type = 'index' AND name = ?")
            .bind(index)
            .fetch_optional(store.pool())
            .await
            .unwrap();
        assert!(row.is_some(), "missing index {index}");
        let _ = row.map(|r| r.try_get::<String, _>("name").unwrap());
    }
}

/// Track D: the leaderboard groups judged runs by n_lanes with mean cost,
/// mean winner quality, win-rate spread across winner models, mean judge
/// agreement, and self-heal recoveries (0 when the column has not landed).
/// Non-judged runs and runs without a winner are excluded.
#[tokio::test]
async fn leaderboard_groups_judged_runs_by_n_lanes() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();

    // Group A: two 3-lane judged runs.
    let run_a1 = store.create_run("brief a1", 3, 100).await.unwrap();
    for idx in 0..3 {
        store.insert_lane(&run_a1.id, idx, "{}").await.unwrap();
    }
    store
        .start_impl(&run_a1.id, 0, "sprite", "url", "glm-5.3-flash", 0, 0)
        .await
        .unwrap();
    store
        .start_impl(&run_a1.id, 1, "sprite", "url", "glm-5.3-flash", 0, 0)
        .await
        .unwrap();
    store
        .start_validation(&run_a1.id, 0, "deepseek-v4.1-flash", 0, 0)
        .await
        .unwrap();
    store
        .finish_validation(&run_a1.id, 0, "pass", "summary", 80.0)
        .await
        .unwrap();
    store
        .start_validation(&run_a1.id, 1, "deepseek-v4.1-flash", 0, 0)
        .await
        .unwrap();
    store
        .finish_validation(&run_a1.id, 1, "pass", "summary", 60.0)
        .await
        .unwrap();
    store
        .finish_run(&run_a1.id, "judged", "Winner.", 0, Some(1.0), 200)
        .await
        .unwrap();
    store
        .set_run_judge_verdicts(&run_a1.id, "[0, 0, 1]")
        .await
        .unwrap();

    let run_a2 = store.create_run("brief a2", 3, 150).await.unwrap();
    store.insert_lane(&run_a2.id, 0, "{}").await.unwrap();
    store
        .start_impl(&run_a2.id, 0, "sprite", "url", "deepseek-v4.1-flash", 0, 0)
        .await
        .unwrap();
    store
        .start_validation(&run_a2.id, 0, "deepseek-v4.1-flash", 0, 0)
        .await
        .unwrap();
    store
        .finish_validation(&run_a2.id, 0, "pass", "summary", 90.0)
        .await
        .unwrap();
    store
        .finish_run(&run_a2.id, "judged", "Winner.", 0, Some(3.0), 250)
        .await
        .unwrap();
    store
        .set_run_judge_verdicts(&run_a2.id, "[0, 0]")
        .await
        .unwrap();

    // Third 3-lane judged run: another deepseek winner.
    let run_a3 = store.create_run("brief a3", 3, 175).await.unwrap();
    store.insert_lane(&run_a3.id, 0, "{}").await.unwrap();
    store
        .start_impl(&run_a3.id, 0, "sprite", "url", "deepseek-v4.1-flash", 0, 0)
        .await
        .unwrap();
    store
        .start_validation(&run_a3.id, 0, "deepseek-v4.1-flash", 0, 0)
        .await
        .unwrap();
    store
        .finish_validation(&run_a3.id, 0, "pass", "summary", 100.0)
        .await
        .unwrap();
    store
        .finish_run(&run_a3.id, "judged", "Winner.", 0, Some(1.0), 260)
        .await
        .unwrap();
    store
        .set_run_judge_verdicts(&run_a3.id, "[0]")
        .await
        .unwrap();

    // Group B: one 5-lane partial run (winner among survivors still counts).
    let run_b = store.create_run("brief b", 5, 300).await.unwrap();
    store.insert_lane(&run_b.id, 0, "{}").await.unwrap();
    store
        .start_impl(&run_b.id, 0, "sprite", "url", "glm-5.3-flash", 0, 0)
        .await
        .unwrap();
    store
        .start_validation(&run_b.id, 0, "deepseek-v4.1-flash", 0, 0)
        .await
        .unwrap();
    store
        .finish_validation(&run_b.id, 0, "pass", "summary", 70.0)
        .await
        .unwrap();
    store
        .finish_run(&run_b.id, "partial", "Winner.", 0, None, 400)
        .await
        .unwrap();

    // Excluded: a failed run with no winner, and a queued run.
    let run_x = store.create_run("brief x", 2, 350).await.unwrap();
    store
        .finish_run(&run_x.id, "failed", "No winner.", 0, Some(0.5), 360)
        .await
        .unwrap();
    store.create_run("brief y", 2, 360).await.unwrap();

    let groups = store.leaderboard().await.unwrap();
    assert_eq!(groups.len(), 2, "two agent-count groups");
    assert_eq!(groups[0].n_lanes, 3);
    assert_eq!(groups[0].runs, 3);
    assert_eq!(groups[0].mean_cost, Some((1.0 + 3.0 + 1.0) / 3.0));
    // Winner-lane qualities: 80, 90 and 100 — non-winner lanes never enter
    // the mean.
    assert_eq!(groups[0].mean_quality, Some(90.0));
    // Winners: one glm-5.3-flash, two deepseek-v4.1-flash over 3 runs.
    let glm_rate = 1.0 / 3.0;
    let ds_rate = 2.0 / 3.0;
    assert_eq!(
        groups[0].win_rate_spread,
        Some(ds_rate - glm_rate),
        "spread is max minus min model win share"
    );
    // Agreement: 2/3, 2/2 and 1/1 -> mean 8/9.
    assert_eq!(
        groups[0].mean_agreement,
        Some((2.0 / 3.0 + 1.0 + 1.0) / 3.0)
    );
    assert_eq!(groups[0].self_heals, 0, "column not landed -> tolerate 0");

    assert_eq!(groups[1].n_lanes, 5);
    assert_eq!(groups[1].runs, 1);
    assert_eq!(groups[1].mean_cost, None, "partial run reported no cost");
    assert_eq!(groups[1].mean_quality, Some(70.0));
    assert_eq!(
        groups[1].win_rate_spread, None,
        "a single winner model has no spread"
    );
    assert_eq!(
        groups[1].mean_agreement, None,
        "no verdicts persisted -> no agreement data"
    );
}

/// Track D: the win-rate spread denominator is the count of runs with a
/// KNOWN winner model — runs whose winner lane lacks impl_model (legacy
/// rows) don't shrink every share and fake a spread out of missing data.
async fn seeded_judged_run(store: &Store, brief: &str, created: i64) -> store::Run {
    let run = store.create_run(brief, 3, created).await.unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .finish_run(&run.id, "judged", "Winner.", 0, Some(1.0), created + 100)
        .await
        .unwrap();
    run
}

#[tokio::test]
async fn win_rate_spread_uses_known_winner_denominator() {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();

    // Two glm winners, one deepseek winner, one winner with NO impl_model.
    let a1 = seeded_judged_run(&store, "a1", 100).await;
    store
        .start_impl(&a1.id, 0, "sprite", "url", "glm-5.3-flash", 0, 0)
        .await
        .unwrap();
    let a2 = seeded_judged_run(&store, "a2", 150).await;
    store
        .start_impl(&a2.id, 0, "sprite", "url", "glm-5.3-flash", 0, 0)
        .await
        .unwrap();
    let a3 = seeded_judged_run(&store, "a3", 175).await;
    store
        .start_impl(&a3.id, 0, "sprite", "url", "deepseek-v4.1-flash", 0, 0)
        .await
        .unwrap();
    // a4's winner lane exists but was never started (impl_model stays NULL).
    let _a4 = seeded_judged_run(&store, "a4", 200).await;

    let groups = store.leaderboard().await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].runs, 4, "the no-model run is still a judged run");
    // Shares over KNOWN winners: glm 2/3, deepseek 1/3 -> spread 1/3
    // (not 2/4 - 1/4 = 1/4, which shrinks every share and fakes 25%).
    assert_eq!(groups[0].win_rate_spread, Some(1.0 / 3.0));
}
