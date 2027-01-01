// A redb 4.2.0 store (tests/fixtures/redb-v4-store.redb) with every table in
// use: FORGE_KV (agent memory, lifecycle, data.store, wiki page),
// FORGE_SCHEDULES (JSON with Option fields populated), FORGE_CORRELATIONS and
// FORGE_WAKE_SECRETS. The redb 5 build must open it, read everything back
// unchanged, write, and keep the data across a reopen — no migration.
use forge::runtime::storage::{ForgeStorage, ScheduleStatus};
use std::path::PathBuf;

fn fixture_copy() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("redb-v4-store.redb");
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/redb-v4-store.redb"
        ),
        &path,
    )
    .unwrap();
    (dir, path)
}

#[test]
fn redb_v4_fixture_reads_writes_and_reopens() {
    let (_dir, path) = fixture_copy();
    {
        let storage = ForgeStorage::open(&path).unwrap();
        // FORGE_KV
        assert_eq!(
            storage.get("agent:sensei:memory").unwrap().as_deref(),
            Some(r#"{"mastery":"rust","level":3,"note":null}"#)
        );
        assert_eq!(
            storage.get("agent:sensei:lifecycle").unwrap().as_deref(),
            Some("ready")
        );
        assert_eq!(
            storage
                .get("agent:slack_specialist:lifecycle")
                .unwrap()
                .as_deref(),
            Some("ready")
        );
        assert_eq!(
            storage.get("data:example:key").unwrap().as_deref(),
            Some("value")
        );
        assert_eq!(
            storage.get("page:home").unwrap().as_deref(),
            Some("<p>fixture</p>")
        );
        assert_eq!(
            storage
                .get("agent:slack_specialist:memory")
                .unwrap()
                .as_deref(),
            Some(r#"{"thread_ts":"T1"}"#)
        );
        // FORGE_SCHEDULES — JSON Option fields survive the version step.
        let state = storage
            .get_schedule_state("sensei", "mastery_review")
            .unwrap()
            .unwrap();
        assert_eq!(state.next_run_at_ms, 1_700_000_000_000);
        assert_eq!(state.last_run_at_ms, Some(1_699_999_000_000));
        assert_eq!(state.last_status, ScheduleStatus::Success);
        assert_eq!(state.consecutive_errors, 2);
        assert_eq!(state.claimed_by.as_deref(), Some("inst-fixture"));
        assert_eq!(state.claim_expires_at_ms, Some(1_700_000_300_000));
        // FORGE_CORRELATIONS
        assert_eq!(
            storage
                .lookup_correlation("sensei", "thread_ts", "T1")
                .unwrap()
                .as_deref(),
            Some("sensei")
        );
        assert_eq!(
            storage
                .lookup_correlation("slack_specialist", "thread_ts", "T1")
                .unwrap()
                .as_deref(),
            Some("slack_specialist")
        );
        // FORGE_WAKE_SECRETS
        assert_eq!(
            storage
                .lookup_wake_secret("mastermind", "pr_merged")
                .unwrap()
                .as_deref(),
            Some("deadbeefcafe")
        );
        // Write through the new build, in every table.
        storage.store("data:new:key", "written-by-redb-5").unwrap();
        storage
            .upsert_schedule_state(
                "sensei",
                "mastery_review",
                &forge::runtime::storage::ScheduleState::fresh(1_700_000_600_000),
            )
            .unwrap();
        storage
            .upsert_correlation("sensei", "thread_ts", "T2", "sensei")
            .unwrap();
        storage
            .upsert_wake_secret("mastermind", "issue_opened", "0123456789ab")
            .unwrap();
    }
    let storage = ForgeStorage::open(&path).unwrap();
    assert_eq!(
        storage.get("data:new:key").unwrap().as_deref(),
        Some("written-by-redb-5")
    );
    assert_eq!(
        storage
            .get_schedule_state("sensei", "mastery_review")
            .unwrap()
            .unwrap()
            .next_run_at_ms,
        1_700_000_600_000
    );
    assert_eq!(
        storage
            .lookup_correlation("sensei", "thread_ts", "T2")
            .unwrap()
            .as_deref(),
        Some("sensei")
    );
    assert_eq!(
        storage
            .lookup_wake_secret("mastermind", "issue_opened")
            .unwrap()
            .as_deref(),
        Some("0123456789ab")
    );
    // Pre-existing rows are untouched by the writes.
    assert_eq!(
        storage.get("agent:sensei:memory").unwrap().as_deref(),
        Some(r#"{"mastery":"rust","level":3,"note":null}"#)
    );
}
