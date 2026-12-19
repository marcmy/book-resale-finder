use crate::files::{export, normalize_identifier, read_asins};
use crate::model::{
    Config, Identifier, Lookup, LookupError, Offer, Progress, Quota, ResultRow, ScanOptions,
    Summary,
};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

struct Group {
    id: Identifier,
    indices: Vec<usize>,
}

#[derive(Clone)]
enum Outcome {
    Match(Offer),
    NoMatch,
    Failed,
}

#[derive(Default)]
struct ScanState {
    outcomes: Vec<Option<Outcome>>,
    completed: usize,
    found: usize,
    failed: usize,
    quota_stop: Option<String>,
}

fn get_quota(client: &(impl Lookup + Sync), warnings: &mut Vec<String>) -> Result<Quota> {
    match client.quota() {
        Ok(quota) => Ok(quota),
        Err(LookupError::Cancelled) => Err(LookupError::Cancelled.into()),
        Err(err) => {
            let message = format!("Could not read the eBay Browse quota: {err}");
            if !warnings.contains(&message) {
                warnings.push(message);
            }
            Ok(Quota::default())
        }
    }
}

fn reconcile_quota(start: Quota, end: Quota, calls: u64) -> Quota {
    let Some(remaining) = start.remaining else {
        return end;
    };
    let locally_expected = remaining.saturating_sub(calls);
    if end
        .remaining
        .is_some_and(|actual| actual <= locally_expected)
    {
        return end;
    }
    Quota {
        limit: start.limit.or(end.limit),
        used: start.used.map(|used| used.saturating_add(calls)),
        remaining: Some(locally_expected),
        reset_at: end.reset_at.or(start.reset_at),
        resource: if end.resource.is_empty() {
            start.resource
        } else {
            end.resource
        },
        estimated: true,
    }
}

pub fn scan(
    config: &Config,
    opts: &ScanOptions,
    client: &(impl Lookup + Sync),
    cancel: &AtomicBool,
    report: impl Fn(Progress) + Sync,
) -> Result<Summary> {
    let start = Instant::now();
    let cancelled = || cancel.load(Ordering::Acquire);
    if cancelled() {
        return Err(LookupError::Cancelled.into());
    }
    let originals = read_asins(&opts.input_file)?;
    let mut groups: Vec<Group> = Vec::new();
    let mut group_for = HashMap::new();
    for (index, raw) in originals.iter().enumerate() {
        let id = normalize_identifier(raw);
        let key = id.primary().to_lowercase();
        let next = groups.len();
        let i = *group_for.entry(key).or_insert(next);
        if i == next {
            groups.push(Group {
                id,
                indices: vec![index],
            });
        } else {
            groups[i].indices.push(index);
        }
    }
    if cancelled() {
        return Err(LookupError::Cancelled.into());
    }
    let mut warnings = Vec::new();
    let starting = get_quota(client, &mut warnings)?;
    if starting.remaining.is_none() {
        warnings.push("Could not determine eBay's shared Browse quota; the reserve cannot be enforced for this scan.".into());
    }
    client.set_budget(&starting, opts.quota_reserve);

    let state = Mutex::new(ScanState {
        outcomes: vec![None; groups.len()],
        ..ScanState::default()
    });
    let next_group = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let client_cancelled = AtomicBool::new(false);
    let worker_count = config.max_workers.clamp(1, 32).min(groups.len());
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                while !cancelled() && !stopped.load(Ordering::Acquire) {
                    let i = next_group.fetch_add(1, Ordering::Relaxed);
                    let Some(group) = groups.get(i) else {
                        break;
                    };
                    // Other workers can stop scheduling after we claim our index.
                    if cancelled() || stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let outcome =
                        match client.find(&group.id, opts.include_shipping, opts.retry_unmatched) {
                            Ok(Some(offer)) => Outcome::Match(offer),
                            Ok(None) => Outcome::NoMatch,
                            Err(LookupError::Other(_)) => Outcome::Failed,
                            Err(LookupError::Cancelled) => {
                                client_cancelled.store(true, Ordering::Release);
                                stopped.store(true, Ordering::Release);
                                break;
                            }
                            Err(LookupError::Quota(reason)) => {
                                stopped.store(true, Ordering::Release);
                                let mut state = state.lock().expect("scan state");
                                state.quota_stop.get_or_insert(reason);
                                break;
                            }
                        };

                    let mut state = state.lock().expect("scan state");
                    let n = group.indices.len();
                    state.completed += n;
                    let status = match &outcome {
                        Outcome::Match(_) => {
                            state.found += n;
                            "Found listing"
                        }
                        Outcome::NoMatch => "No match",
                        Outcome::Failed => {
                            state.failed += n;
                            "Lookup failed"
                        }
                    };
                    state.outcomes[i] = Some(outcome);
                    // Serialize callbacks with the count so GUI updates stay monotonic.
                    report(Progress {
                        completed: state.completed,
                        total: originals.len(),
                        current_identifier: group.id.original.clone(),
                        found: state.found,
                        failed: state.failed,
                        status: status.into(),
                        counts: client.counts(),
                    });
                }
            });
        }
    });

    if cancelled() || client_cancelled.load(Ordering::Acquire) {
        return Err(LookupError::Cancelled.into());
    }
    let mut state = state.into_inner().expect("scan state");
    let ending = get_quota(client, &mut warnings)?;
    let counts = client.counts();
    let quota = reconcile_quota(starting, ending, counts.total());
    if quota.estimated {
        warnings.push("eBay quota reporting had not caught up; the remaining Browse quota was adjusted locally.".into());
    }
    let mut rows: Vec<_> = originals
        .into_iter()
        .map(|asin| ResultRow { asin, offer: None })
        .collect();
    let mut no_match = 0;
    let mut skipped = 0;
    for (group, outcome) in groups.iter().zip(state.outcomes.iter_mut()) {
        match outcome.take() {
            Some(Outcome::Match(offer)) => {
                for &index in &group.indices {
                    rows[index].offer = Some(offer.clone());
                }
            }
            Some(Outcome::NoMatch) => no_match += group.indices.len(),
            Some(Outcome::Failed) => {}
            None => skipped += group.indices.len(),
        }
    }
    let stopped_for_quota = state.quota_stop.is_some();
    if let Some(reason) = state.quota_stop {
        warnings.push(reason);
    }
    if cancelled() {
        return Err(LookupError::Cancelled.into());
    }
    let output_files = export(
        &rows,
        &opts.output_dir,
        &config.output_prefix,
        opts.output_format,
    )?;
    if cancelled() {
        for path in &output_files {
            let _ = std::fs::remove_file(path);
        }
        return Err(LookupError::Cancelled.into());
    }
    Ok(Summary {
        total_identifiers: rows.len(),
        unique_identifiers: groups.len(),
        found: state.found,
        no_match,
        failed: state.failed,
        skipped,
        counts,
        output_files,
        elapsed_seconds: start.elapsed().as_secs_f64(),
        quota,
        stopped_for_quota,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Counts, OutputFormat};
    use std::fs;

    struct Fake {
        calls: Mutex<Vec<(String, bool)>>,
        requests_until_stop: usize,
    }

    impl Lookup for Fake {
        fn quota(&self) -> Result<Quota, LookupError> {
            Ok(Quota {
                limit: Some(5000),
                used: Some(100),
                remaining: Some(4900),
                resource: "buy.browse".into(),
                ..Quota::default()
            })
        }
        fn set_budget(&self, _: &Quota, _: u64) {}
        fn counts(&self) -> Counts {
            Counts {
                search: self.calls.lock().unwrap().len() as u64,
                detail: 0,
            }
        }
        fn find(
            &self,
            id: &Identifier,
            _: bool,
            retry_unmatched: bool,
        ) -> Result<Option<Offer>, LookupError> {
            let mut calls = self.calls.lock().unwrap();
            if calls.len() >= self.requests_until_stop {
                return Err(LookupError::Quota("Browse quota reserve reached".into()));
            }
            calls.push((id.primary().into(), retry_unmatched));
            Ok(Some(Offer {
                title: format!("Title {}", id.primary()),
                best_price: 10.0,
                condition: "Good".into(),
                listing_url: "https://www.ebay.com/itm/1".into(),
                ..Offer::default()
            }))
        }
    }

    fn setup(requests_until_stop: usize) -> (tempfile::TempDir, ScanOptions, Fake) {
        let dir = tempfile::tempdir().unwrap();
        let opts = ScanOptions {
            input_file: dir.path().join("masterlist.csv"),
            output_dir: dir.path().join("outputs"),
            include_shipping: false,
            retry_unmatched: true,
            output_format: OutputFormat::Both,
            quota_reserve: 100,
        };
        fs::write(
            &opts.input_file,
            "ASIN\n0306406152\nB000HCWBCG\n9780306406157\n",
        )
        .unwrap();
        let fake = Fake {
            calls: Mutex::new(Vec::new()),
            requests_until_stop,
        };
        (dir, opts, fake)
    }

    #[test]
    fn scans_each_normalized_id_once_and_keeps_input_order() {
        let (_dir, opts, fake) = setup(10);
        let cancel = AtomicBool::new(false);
        let progress = Mutex::new(Vec::new());
        let summary = scan(&Config::default(), &opts, &fake, &cancel, |p| {
            progress.lock().unwrap().push(p.completed)
        })
        .unwrap();
        assert_eq!(
            (
                summary.total_identifiers,
                summary.unique_identifiers,
                summary.found
            ),
            (3, 2, 3)
        );
        assert_eq!(summary.output_files.len(), 2);
        assert_eq!(summary.quota.remaining, Some(4898));
        assert!(summary.quota.estimated);
        assert!(fake.calls.lock().unwrap().iter().all(|(_, retry)| *retry));
        let csv = fs::read_to_string(&summary.output_files[0]).unwrap();
        let ids: Vec<_> = csv
            .lines()
            .skip(1)
            .map(|row| row.split(',').next().unwrap())
            .collect();
        assert_eq!(ids, ["0306406152", "B000HCWBCG", "9780306406157"]);
        let points = progress.into_inner().unwrap();
        assert_eq!(points.last(), Some(&3));
        assert!(points.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn quota_stop_exports_matched_duplicates_and_blank_skipped_rows() {
        let (_dir, opts, fake) = setup(1);
        let config = Config {
            max_workers: 1,
            ..Config::default()
        };
        let summary = scan(&config, &opts, &fake, &AtomicBool::new(false), |_| {}).unwrap();
        assert!(summary.stopped_for_quota);
        assert_eq!((summary.found, summary.skipped), (2, 1));
        assert_eq!(
            fs::read_to_string(&summary.output_files[0])
                .unwrap()
                .lines()
                .nth(2),
            Some("B000HCWBCG,,,,")
        );
    }

    #[test]
    fn explicit_cancellation_produces_no_partial_export() {
        let (_dir, opts, fake) = setup(10);
        let cancel = AtomicBool::new(false);
        let error = scan(
            &Config {
                max_workers: 1,
                ..Config::default()
            },
            &opts,
            &fake,
            &cancel,
            |_| {
                cancel.store(true, Ordering::Release);
            },
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LookupError>(),
            Some(LookupError::Cancelled)
        ));
        assert!(!opts.output_dir.exists());
    }
}
