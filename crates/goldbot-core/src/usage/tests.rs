use std::{fs, io::Write, sync::Mutex};

use chrono::Days;
use tempfile::tempdir;

use super::*;

fn date(day: &str) -> NaiveDate {
    day.parse().unwrap()
}

fn row(day: &str, tokens: Option<u64>) -> Entry {
    Entry {
        id: Uuid::new_v4().to_string(),
        date: day.into(),
        project: project_key(Path::new("project")),
        model: "mock/alpha".into(),
        tokens,
    }
}

#[derive(Default)]
struct Capture(Mutex<Vec<Entry>>);

impl Sink for Capture {
    fn finish(&self, entry: Entry) {
        self.0.lock().unwrap().push(entry);
    }
}

#[test]
fn each_attempt_finishes_once_with_its_last_terminal_usage() {
    let sink = Arc::new(Capture::default());
    let meter = Meter::new(Path::new("secret/project"), sink.clone());
    {
        let mut call = meter.start("Mock", "a");
        call.report(Some(7));
        call.report(Some(10));
        call.report(Some(10));
    }
    drop(meter.start("Mock", "a"));
    meter.start("Mock", "b").report(Some(0));
    let rows = sink.0.lock().unwrap();
    assert_eq!(rows.len(), 3);
    assert_ne!(rows[0].id, rows[1].id);
    assert_eq!(rows[0].tokens, Some(10));
    assert_eq!(rows[1].tokens, None);
    assert_eq!(rows[2].tokens, Some(0));
    assert_eq!(rows[2].model, "mock/b");
    assert!(!serde_json::to_string(&*rows).unwrap().contains("secret"));
}

#[test]
fn worker_meters_share_one_journal_but_never_share_receipts() {
    let sink = Arc::new(Capture::default());
    let parent = Meter::new(Path::new("project"), sink.clone());
    let scoped = || {
        let mut meter = parent.clone();
        let counts = Arc::new(Mutex::new(Counts::default()));
        let copy = counts.clone();
        meter.observe(move |tokens| copy.lock().unwrap().record(tokens));
        (meter, counts)
    };
    let (a, first) = scoped();
    let (b, second) = scoped();
    let mut pending = a.start("mock", "same");
    pending.report(Some(4));
    b.start("mock", "same").report(Some(0));
    parent.start("mock", "same").report(Some(99));
    drop(a.clone().start("mock", "same"));
    pending.report(Some(6));
    pending.report(Some(6));
    drop(pending);
    assert_eq!(
        *first.lock().unwrap(),
        Counts {
            tokens: 6,
            reported: 1,
            missing: 1
        }
    );
    assert_eq!(
        *second.lock().unwrap(),
        Counts {
            tokens: 0,
            reported: 1,
            missing: 0
        }
    );
    let rows = sink.0.lock().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows.iter().filter_map(|row| row.tokens).sum::<u64>(), 105);
}

#[test]
fn calendar_pads_both_edges_and_counts_only_known_receipts() {
    let dir = tempdir().unwrap();
    let first = date("2024-02-29");
    let today = first + Days::new(364);
    for (day, value) in [
        ("2024-02-01", Some(3)),
        ("2024-02-25", Some(4)),
        ("2024-02-26", Some(5)),
        ("2024-02-29", Some(6)),
        ("2024-02-29", None),
        ("2024-03-03", Some(7)),
        ("2024-03-04", Some(8)),
        ("2024-12-30", Some(10)),
        ("2025-01-01", Some(11)),
        ("2025-01-05", None),
        ("2025-01-06", Some(0)),
        ("2025-02-23", Some(14)),
        ("2025-02-27", Some(15)),
        ("2025-02-28", Some(16)),
    ] {
        store::append(dir.path(), &row(day, value)).unwrap();
    }
    let report = store::read(dir.path(), today);
    assert!(!report.degraded);
    assert_eq!(
        report.day(first),
        Counts {
            tokens: 6,
            reported: 1,
            missing: 1
        }
    );
    assert_eq!(
        report.month(first),
        (
            date("2024-02-01"),
            first,
            Counts {
                tokens: 18,
                reported: 4,
                missing: 1
            }
        )
    );
    assert_eq!(
        report.week(first),
        (
            date("2024-02-26"),
            date("2024-03-03"),
            Counts {
                tokens: 18,
                reported: 3,
                missing: 1
            }
        )
    );
    let week = report.week(date("2025-01-01"));
    assert_eq!(
        week,
        (
            date("2024-12-30"),
            date("2025-01-05"),
            Counts {
                tokens: 21,
                reported: 2,
                missing: 1
            }
        )
    );
    assert_eq!(report.day(date("2025-01-05")).missing, 1);
    assert_eq!(report.day(date("2025-01-06")).reported, 1);
    assert_eq!(report.day(date("2025-01-07")), Counts::default());
    assert_eq!(report.week(today).1, today);
    assert_eq!(report.week(today).2.tokens, 15);
    assert_eq!(report.month(today).1, today);
    assert_eq!(report.month(today).2.tokens, 29);
    assert_eq!(report.days.last_key_value().unwrap().0, &today);
    assert_eq!(
        UsageReport::first_day(date("2025-01-01") + Days::new(364)),
        date("2024-12-30")
    );
}

#[test]
fn next_writer_can_append_before_previous_sync() {
    let dir = tempdir().unwrap();
    let day = "2026-12-30";
    let pending = store::append_line(dir.path(), &row(day, Some(3))).unwrap();
    store::append(dir.path(), &row(day, Some(4))).unwrap();
    pending.sync_data().unwrap();
    let report = store::read(dir.path(), date(day));
    assert!(!report.degraded);
    assert_eq!(report.day(date(day)).reported, 2);
    assert_eq!(report.day(date(day)).tokens, 7);
}

#[test]
fn restart_deduplicates_and_isolates_torn_tail_before_the_next_append() {
    let dir = tempdir().unwrap();
    let path = dir.path();
    let today = date("2026-12-30");
    let entry = row("2026-12-30", Some(45));
    store::append(path, &entry).unwrap();
    store::append(path, &entry).unwrap();
    let report = store::read(path, today);
    assert_eq!(report.day(today).tokens, 45);
    assert!(!report.degraded);
    let shard = path.join("2026-12.jsonl");
    fs::OpenOptions::new()
        .append(true)
        .open(&shard)
        .unwrap()
        .write_all(br#"{"id":"partial"#)
        .unwrap();
    store::append(path, &row("2026-12-30", Some(17))).unwrap();
    let report = store::read(path, today);
    assert!(report.degraded);
    assert_eq!(
        report.day(today),
        Counts {
            tokens: 62,
            reported: 2,
            missing: 0
        }
    );
}

#[tokio::test]
async fn shutdown_waits_for_cancelled_call_and_concurrent_writers() {
    let temp = tempdir().unwrap();
    let one = Journal::new(temp.path());
    let two = Journal::new(temp.path());
    let first = one.meter(Path::new("a"));
    let second = two.meter(Path::new("b"));
    let interrupted = first.start("p", "m");
    for _ in 0..12 {
        first.start("p", "m").report(Some(3));
        second.start("p", "n").report(Some(4));
    }
    let flush = async {
        one.flush().await;
        two.flush().await;
    };
    let cancel = async {
        tokio::task::yield_now().await;
        drop(interrupted);
    };
    tokio::join!(flush, cancel);
    let report = Journal::new(temp.path()).query().await;
    assert!(!report.degraded);
    assert_eq!(
        report.days.values().map(|d| d.total.tokens).sum::<u64>(),
        84
    );
    assert_eq!(
        report.days.values().map(|d| d.total.reported).sum::<u64>(),
        24
    );
    assert_eq!(
        report.days.values().map(|d| d.total.missing).sum::<u64>(),
        1
    );
    let other = Journal::new(&temp.path().join("other")).query().await;
    assert!(other.days.is_empty() && !other.degraded);
}

#[test]
fn locked_shard_rejects_append_without_overwriting_existing_receipts() {
    let temp = tempdir().unwrap();
    let day = "2026-12-30";
    store::append(temp.path(), &row(day, Some(5))).unwrap();
    let shard = fs::File::open(temp.path().join("2026-12.jsonl")).unwrap();
    shard.lock().unwrap();
    let error = store::append(temp.path(), &row(day, Some(7))).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    shard.unlock().unwrap();
    let report = store::read(temp.path(), date(day));
    assert_eq!(report.day(date(day)).tokens, 5);
    assert_eq!(report.day(date(day)).reported, 1);
}

#[tokio::test]
async fn storage_failure_is_visible_across_process_lifetimes() {
    let temp = tempdir().unwrap();
    fs::write(temp.path().join("usage"), "occupied").unwrap();
    let journal = Journal::new(temp.path());
    journal
        .meter(Path::new("a"))
        .start("p", "m")
        .report(Some(12));
    let report = journal.query().await;
    assert!(report.degraded && report.days.is_empty());
    assert!(Journal::new(temp.path()).query().await.degraded);
}

#[test]
fn local_day_is_frozen_at_completion_across_zone_and_dst_changes() {
    struct Clock {
        time: Mutex<chrono::DateTime<chrono::FixedOffset>>,
        dates: Mutex<Vec<String>>,
    }
    impl Sink for Clock {
        fn today(&self) -> NaiveDate {
            self.time.lock().unwrap().date_naive()
        }
        fn finish(&self, entry: Entry) {
            self.dates.lock().unwrap().push(entry.date);
        }
    }
    let clock = Arc::new(Clock {
        time: Mutex::new("2024-12-31T23:59:59+08:00".parse().unwrap()),
        dates: Mutex::default(),
    });
    let meter = Meter::new(Path::new("sample"), clock.clone());
    for end in [
        "2025-01-01T00:00:01+08:00",
        "2025-03-09T01:59:59-05:00",
        "2025-03-09T03:00:00-04:00",
        "2025-11-02T01:30:00-04:00",
        "2025-11-02T01:30:00-05:00",
    ] {
        let mut call = meter.start("p", "m");
        call.report(Some(1));
        *clock.time.lock().unwrap() = end.parse().unwrap();
        drop(call);
    }
    assert_eq!(
        *clock.dates.lock().unwrap(),
        [
            "2025-01-01",
            "2025-03-09",
            "2025-03-09",
            "2025-11-02",
            "2025-11-02"
        ]
    );
}

#[tokio::test]
async fn refreshed_query_sees_another_engine_and_excludes_sensitive_identifiers() {
    let temp = tempdir().unwrap();
    let reader = Journal::new(temp.path());
    let writer = Journal::new(temp.path());
    let meter = writer.meter(Path::new("private-workspace"));
    for (i, model) in ["sk-test-secret", "C:/private/model", "https://private"]
        .into_iter()
        .enumerate()
    {
        meter.start("mock", model).report(Some(5));
        writer.flush().await;
        let report = reader.query().await;
        assert_eq!(
            report
                .days
                .values()
                .map(|day| day.total.tokens)
                .sum::<u64>(),
            (i as u64 + 1) * 5
        );
        assert_eq!(reader.query().await.days, report.days);
    }
    for file in fs::read_dir(temp.path().join("usage")).unwrap() {
        let content = fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!content.contains("secret") && !content.contains("private"));
    }
}
