use std::collections::{BTreeMap, BTreeSet};

use anyhow::ensure;
use spatial_sdk::api::ControlOption;
use spatial_sdk::protocol::FacetColumn;
use spatial_sdk::{AttachmentMap, Result};
use time::OffsetDateTime;

pub(crate) const NONE: &str = "none";
const CREATED_AT: &str = "std.created_at";
const MEDIA_LENGTH: &str = "std.media_length_bucket";
const DURATION: &str = "std.duration_s";

const LENGTH_BUCKETS: [(f32, &str); 12] = [
    (5.0, "under 5 s"),
    (15.0, "5-15 s"),
    (30.0, "15-30 s"),
    (60.0, "30 s-1 min"),
    (120.0, "1-2 min"),
    (300.0, "2-5 min"),
    (600.0, "5-10 min"),
    (1200.0, "10-20 min"),
    (2400.0, "20-40 min"),
    (3600.0, "40 min-1 h"),
    (7200.0, "1-2 h"),
    (f32::INFINITY, "2 h or more"),
];

pub(crate) struct Facets<'a> {
    columns: BTreeMap<&'a str, (&'a str, &'a FacetColumn)>,
    attachments: &'a AttachmentMap,
    count: usize,
}

pub(crate) struct Axis {
    pub ranks: Vec<u32>,
    pub labels: Vec<Option<String>>,
}

impl Axis {
    pub fn label(&self, rank: u32) -> Option<&str> {
        self.labels[rank as usize].as_deref()
    }
}

impl<'a> Facets<'a> {
    pub fn new(columns: &'a [FacetColumn], attachments: &'a AttachmentMap, count: usize) -> Self {
        let columns = columns
            .iter()
            .map(|column| {
                let (key, display_name) = match column {
                    FacetColumn::NumericF32 {
                        key, display_name, ..
                    }
                    | FacetColumn::Categorical {
                        key, display_name, ..
                    }
                    | FacetColumn::CategoricalInline {
                        key, display_name, ..
                    } => (key.as_str(), display_name.as_str()),
                };
                (key, (display_name, column))
            })
            .collect();
        Self {
            columns,
            attachments,
            count,
        }
    }

    pub fn has_key(&self, key: &str) -> bool {
        key == NONE
            || self.columns.contains_key(key)
            || (key == MEDIA_LENGTH && self.has_duration())
    }

    fn has_duration(&self) -> bool {
        self.columns
            .get(DURATION)
            .is_some_and(|(_, column)| matches!(column, FacetColumn::NumericF32 { .. }))
    }

    pub fn uses_numeric_buckets(&self, key: &str) -> bool {
        key != CREATED_AT
            && self
                .columns
                .get(key)
                .is_some_and(|(_, column)| matches!(column, FacetColumn::NumericF32 { .. }))
    }

    pub fn display_name(&self, key: &str) -> String {
        if let Some((name, _)) = self.columns.get(key) {
            if !name.is_empty() && *name != key {
                return (*name).into();
            }
        }
        match key {
            NONE => "None".into(),
            CREATED_AT => "Created at".into(),
            MEDIA_LENGTH => "Media length".into(),
            "std.hierarchy" => "Hierarchy".into(),
            _ => key
                .strip_prefix("score:")
                .and_then(|channel| channel.split_once(':'))
                .map_or_else(|| key.into(), |(_, name)| name.into()),
        }
    }

    pub fn options(&self, selected: &[String; 3], place_score: Option<&str>) -> Vec<ControlOption> {
        let mut keys: BTreeSet<&str> = self.columns.keys().copied().collect();
        keys.extend(selected.iter().map(String::as_str));
        keys.extend(place_score);
        if self.has_duration() {
            keys.insert(MEDIA_LENGTH);
        }
        keys.remove(NONE);
        std::iter::once(NONE)
            .chain(keys)
            .map(|key| ControlOption {
                value: key.into(),
                label: self.display_name(key),
                detail: (!self.has_key(key)).then(|| "Unavailable".into()),
            })
            .collect()
    }

    pub fn axis(&self, key: &str, bucket_count: usize) -> Result<Axis> {
        if key == NONE {
            return Ok(Axis {
                ranks: vec![0; self.count],
                labels: vec![None],
            });
        }
        let mut values: Vec<_> = match self.columns.get(key) {
            Some((_, column @ FacetColumn::NumericF32 { .. })) => {
                let values = self.numeric(column)?;
                ensure!(
                    values.len() == self.count,
                    "facet {key} must have one value per item"
                );
                if self.uses_numeric_buckets(key) {
                    return Ok(numeric_buckets(&values, bucket_count));
                }
                values
                    .into_iter()
                    .map(|value| value.and_then(utc_day))
                    .collect()
            }
            Some((_, column)) => self
                .attachments
                .categorical(column)?
                .into_iter()
                .map(|value| value.map(str::to_owned))
                .collect(),
            None if key == MEDIA_LENGTH && self.has_duration() => self
                .numeric(self.columns[DURATION].1)?
                .into_iter()
                .map(|value| value.and_then(length_bucket).map(str::to_owned))
                .collect(),
            None => vec![None; self.count],
        };
        ensure!(
            values.len() == self.count,
            "facet {key} must have one value per item"
        );
        if key == MEDIA_LENGTH {
            for value in &mut values {
                if matches!(value.as_deref(), Some("no length" | "(no length)")) {
                    *value = None;
                }
            }
        }
        Ok(rank_values(values, key == MEDIA_LENGTH))
    }

    fn numeric(&self, column: &FacetColumn) -> Result<Vec<Option<f32>>> {
        Ok(self
            .attachments
            .numeric(column)?
            .into_iter()
            .map(|value| value.filter(|value| value.is_finite()))
            .collect())
    }
}

pub(crate) fn missing_label(key: &str) -> &'static str {
    if key == MEDIA_LENGTH {
        "no length"
    } else {
        "(missing)"
    }
}

fn length_bucket(duration: f32) -> Option<&'static str> {
    if duration <= 0.0 {
        return None;
    }
    LENGTH_BUCKETS
        .iter()
        .find_map(|&(bound, label)| (duration < bound).then_some(label))
}

fn utc_day(seconds: f32) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(f64::from(seconds).floor() as i64)
        .ok()
        .map(|timestamp| timestamp.date().to_string())
}

fn rank_values(values: Vec<Option<String>>, media_length: bool) -> Axis {
    let mut labels: Vec<_> = values
        .iter()
        .flatten()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if media_length {
        labels.sort_by_key(|label| {
            LENGTH_BUCKETS
                .iter()
                .position(|(_, name)| label == name)
                .unwrap_or(LENGTH_BUCKETS.len())
        });
    }

    let missing_rank = labels.len() as u32;
    let by_label: BTreeMap<_, _> = labels
        .iter()
        .enumerate()
        .map(|(rank, &label)| (label, rank as u32))
        .collect();
    let ranks: Vec<_> = values
        .iter()
        .map(|value| {
            value
                .as_deref()
                .map_or(missing_rank, |label| by_label[label])
        })
        .collect();
    let mut labels: Vec<_> = labels
        .into_iter()
        .map(|label| Some(label.to_owned()))
        .collect();
    if ranks.contains(&missing_rank) {
        labels.push(None);
    }
    Axis { ranks, labels }
}

fn numeric_buckets(values: &[Option<f32>], count: usize) -> Axis {
    let mut finite = values.iter().flatten().copied();
    let Some(first) = finite.next() else {
        return rank_values(vec![None; values.len()], false);
    };
    let (min, max) = finite.fold((first, first), |(min, max), value| {
        (min.min(value), max.max(value))
    });
    if min == max {
        return rank_values(
            values
                .iter()
                .map(|value| value.map(|_| min.to_string()))
                .collect(),
            false,
        );
    }

    let min = f64::from(min);
    let max = f64::from(max);
    let width = (max - min) / count as f64;
    let bounds: Vec<_> = (0..=count)
        .map(|index| {
            if index == count {
                max
            } else {
                min + width * index as f64
            }
        })
        .collect();
    let indices: Vec<_> = values
        .iter()
        .map(|value| {
            value.map(|value| {
                let index = bounds.partition_point(|bound| *bound <= f64::from(value));
                index.saturating_sub(1).min(count - 1)
            })
        })
        .collect();
    let occupied: BTreeSet<_> = indices.iter().flatten().copied().collect();
    let mut ranks = vec![0; count];
    let mut labels = Vec::with_capacity(occupied.len() + 1);
    for index in occupied {
        ranks[index] = labels.len() as u32;
        let close = if index + 1 == count { ']' } else { ')' };
        labels.push(Some(format!(
            "[{}, {}{close}",
            format_bound(bounds[index], width),
            format_bound(bounds[index + 1], width)
        )));
    }
    let missing = labels.len() as u32;
    if indices.iter().any(Option::is_none) {
        labels.push(None);
    }
    Axis {
        ranks: indices
            .into_iter()
            .map(|index| index.map_or(missing, |index| ranks[index]))
            .collect(),
        labels,
    }
}

fn format_bound(value: f64, width: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    let decimal_places = (-width.log10().floor() + 1.0).max(0.0) as usize;
    if decimal_places <= 6 && value.abs() < 1e7 {
        let text = format!("{value:.decimal_places$}");
        if decimal_places == 0 {
            text
        } else {
            text.trim_end_matches('0').trim_end_matches('.').into()
        }
    } else {
        let precision =
            ((value.abs().log10().floor() - width.log10().floor()) + 1.0).max(1.0) as usize;
        format!("{value:.precision$e}")
    }
}
