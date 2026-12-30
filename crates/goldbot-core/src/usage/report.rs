use std::collections::BTreeMap;

use chrono::{Datelike, Days, Months, NaiveDate};
use serde::{Deserialize, Serialize};

/// reported 为 0 时，tokens 不代表真实零用量。missing 为没有可信终值的调用数。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub tokens: u64,
    pub reported: u64,
    pub missing: u64,
}

impl Counts {
    pub(crate) fn record(&mut self, tokens: Option<u64>) {
        self.add(Self::receipt(tokens));
    }

    fn receipt(tokens: Option<u64>) -> Self {
        Self {
            tokens: tokens.unwrap_or_default(),
            reported: u64::from(tokens.is_some()),
            missing: u64::from(tokens.is_none()),
        }
    }

    fn add(&mut self, other: Self) {
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.reported = self.reported.saturating_add(other.reported);
        self.missing = self.missing.saturating_add(other.missing);
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DayUsage {
    pub total: Counts,
    pub projects: BTreeMap<String, Counts>,
    pub models: BTreeMap<String, Counts>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UsageReport {
    pub today: NaiveDate,
    /// 包含年历最左一天对应的完整周和月所需的更早记录。没有记录的日期不插入。
    pub days: BTreeMap<NaiveDate, DayUsage>,
    /// 存在读写错误、损坏或冲突记录，已知值可能不完整。
    pub degraded: bool,
}

impl UsageReport {
    pub(super) fn first_day(today: NaiveDate) -> NaiveDate {
        let first = today - Days::new(364);
        monday(first).min(month_start(first))
    }

    pub(super) fn include(
        &mut self,
        date: NaiveDate,
        project: String,
        model: String,
        tokens: Option<u64>,
    ) {
        let counts = Counts::receipt(tokens);
        let day = self.days.entry(date).or_default();
        self.degraded |= day.total.tokens.checked_add(counts.tokens).is_none();
        day.total.add(counts);
        day.projects.entry(project).or_default().add(counts);
        day.models.entry(model).or_default().add(counts);
    }

    pub fn day(&self, date: NaiveDate) -> Counts {
        self.days
            .get(&date)
            .map(|day| day.total)
            .unwrap_or_default()
    }

    /// 所选自然周，周一开始，两端均含，当周截至今天。
    pub fn week(&self, date: NaiveDate) -> (NaiveDate, NaiveDate, Counts) {
        let start = monday(date);
        self.period(start, start + Days::new(6))
    }

    /// 所选自然月，两端均含，当月截至今天。
    pub fn month(&self, date: NaiveDate) -> (NaiveDate, NaiveDate, Counts) {
        let start = month_start(date);
        self.period(start, start + Months::new(1) - Days::new(1))
    }

    fn period(&self, start: NaiveDate, end: NaiveDate) -> (NaiveDate, NaiveDate, Counts) {
        let end = end.min(self.today).max(start);
        let mut total = Counts::default();
        for day in self.days.range(start..=end).map(|(_, day)| day) {
            total.add(day.total);
        }
        (start, end, total)
    }
}

fn monday(date: NaiveDate) -> NaiveDate {
    date - Days::new(date.weekday().num_days_from_monday().into())
}

fn month_start(date: NaiveDate) -> NaiveDate {
    date.with_day(1).unwrap()
}
