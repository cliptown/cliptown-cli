//! Conditional retention preview, not deletion authority. Matching provider
//! observations are not authenticated durable receipts. Never propose pinned
//! or unmatched clips even under count or hard byte pressure.

use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub max_items: i64,
    pub max_bytes: i64,
    pub soft_max_bytes: i64,
    pub large_item_bytes: i64,
}

impl Budget {
    pub const DEFAULT_MAX_ITEMS: i64 = 1000;
    pub const DEFAULT_MAX_BYTES: i64 = 2_000_000_000;
    pub const DEFAULT_LARGE_ITEM_BYTES: i64 = 1 << 20;

    /// Soft limit defaults to 80% of the hard limit, as in the app.
    pub fn new(max_items: i64, max_bytes: i64, soft: Option<i64>, large: i64) -> Self {
        Budget {
            max_items,
            max_bytes,
            soft_max_bytes: soft.unwrap_or(max_bytes / 5 * 4 + max_bytes % 5 * 4 / 5),
            large_item_bytes: large,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(1..=1_000_000).contains(&self.max_items) {
            return Err("max items must be between 1 and 1,000,000".into());
        }
        if self.max_bytes < 1 << 20 {
            return Err("max bytes must be at least 1 MiB".into());
        }
        if self.soft_max_bytes < 0 || self.soft_max_bytes > self.max_bytes {
            return Err("soft limit must be between 0 and the hard limit".into());
        }
        if self.large_item_bytes < 0 {
            return Err("large item size must not be negative".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub id: String,
    pub bytes: i64,
    pub sort_at_ms: i64,
    pub pinned: bool,
    pub backed_up_to_both: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    CountCap,
    SoftLimitBackedUp,
    HardLimitBackedUp,
}

impl Reason {
    pub fn name(self) -> &'static str {
        match self {
            Reason::CountCap => "countCap",
            Reason::SoftLimitBackedUp => "softLimitBackedUp",
            Reason::HardLimitBackedUp => "hardLimitBackedUp",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retirement {
    pub id: String,
    pub reason: Reason,
    pub bytes: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub retirements: Vec<Retirement>,
    pub remaining_items: usize,
    pub remaining_bytes: i64,
    pub over_budget_with_pinned_only: bool,
}

// Dart's String.compareTo compares UTF-16 code units; ids are ASCII
// (base-36 and UUID-like), where that equals byte order.
fn older_first(a: &Candidate, b: &Candidate) -> std::cmp::Ordering {
    a.sort_at_ms
        .cmp(&b.sort_at_ms)
        .then_with(|| a.id.cmp(&b.id))
}

fn larger_first(a: &Candidate, b: &Candidate) -> std::cmp::Ordering {
    b.bytes.cmp(&a.bytes).then_with(|| older_first(a, b))
}

// The final retire! on a path leaves `total`/`unpinned` updated but unread.
#[allow(unused_assignments)]
pub fn plan_retention(candidates: &[Candidate], budget: Budget) -> Result<Plan, String> {
    budget.validate()?;
    let mut ids = HashSet::new();
    let mut total: i64 = 0;
    for item in candidates {
        if item.bytes < 0 {
            return Err(format!("negative size for {}", item.id));
        }
        if !ids.insert(item.id.as_str()) {
            return Err(format!("duplicate id {}", item.id));
        }
        total = total
            .checked_add(item.bytes)
            .ok_or("payload size overflow")?;
    }
    let mut by_age: Vec<&Candidate> = candidates.iter().filter(|c| !c.pinned).collect();
    by_age.sort_by(|a, b| older_first(a, b));
    let eligible_by_age: Vec<&Candidate> = by_age
        .iter()
        .copied()
        .filter(|c| c.backed_up_to_both)
        .collect();
    let mut backed_up_by_size = eligible_by_age.clone();
    backed_up_by_size.sort_by(|a, b| larger_first(a, b));

    let mut retired: HashSet<&str> = HashSet::new();
    let mut retirements = Vec::new();
    let mut unpinned = by_age.len() as i64;
    let mut age_cursor = 0usize;
    let mut size_cursor = 0usize;

    macro_rules! retire {
        ($item:expr, $reason:expr) => {{
            let item: &Candidate = $item;
            retired.insert(item.id.as_str());
            retirements.push(Retirement {
                id: item.id.clone(),
                reason: $reason,
                bytes: item.bytes,
            });
            total -= item.bytes;
            unpinned -= 1;
        }};
    }

    macro_rules! next_oldest {
        () => {{
            while age_cursor < eligible_by_age.len()
                && retired.contains(eligible_by_age[age_cursor].id.as_str())
            {
                age_cursor += 1;
            }
            if age_cursor < eligible_by_age.len() {
                Some(eligible_by_age[age_cursor])
            } else {
                None
            }
        }};
    }
    macro_rules! next_largest_backed_up {
        ($minimum:expr) => {{
            while size_cursor < backed_up_by_size.len()
                && retired.contains(backed_up_by_size[size_cursor].id.as_str())
            {
                size_cursor += 1;
            }
            if size_cursor >= backed_up_by_size.len() {
                None
            } else {
                let item = backed_up_by_size[size_cursor];
                if item.bytes >= $minimum {
                    Some(item)
                } else {
                    None
                }
            }
        }};
    }

    while unpinned > budget.max_items {
        let Some(item) = next_oldest!() else { break };
        retire!(item, Reason::CountCap);
    }
    while total > budget.soft_max_bytes {
        let Some(item) = next_largest_backed_up!(budget.large_item_bytes) else {
            break;
        };
        retire!(item, Reason::SoftLimitBackedUp);
    }
    while total > budget.max_bytes {
        if let Some(item) = next_largest_backed_up!(0) {
            retire!(item, Reason::HardLimitBackedUp);
            continue;
        }
        break;
    }

    Ok(Plan {
        remaining_items: candidates.len() - retirements.len(),
        retirements,
        remaining_bytes: total,
        over_budget_with_pinned_only: total > budget.max_bytes && unpinned == 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn matches_the_app_golden_vectors() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/eviction_vectors.json"
        );
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let vectors = doc["vectors"].as_array().unwrap();
        assert!(vectors.len() >= 100);
        for (n, v) in vectors.iter().enumerate() {
            let b = &v["budget"];
            let budget = Budget {
                max_items: b["max_items"].as_i64().unwrap(),
                max_bytes: b["max_bytes"].as_i64().unwrap(),
                soft_max_bytes: b["soft_max_bytes"].as_i64().unwrap(),
                large_item_bytes: b["large_item_bytes"].as_i64().unwrap(),
            };
            let candidates: Vec<Candidate> = v["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| Candidate {
                    id: c["id"].as_str().unwrap().to_owned(),
                    bytes: c["bytes"].as_i64().unwrap(),
                    sort_at_ms: c["sort_at_ms"].as_i64().unwrap(),
                    pinned: c["pinned"].as_bool().unwrap(),
                    backed_up_to_both: c["backed_up_to_both"].as_bool().unwrap(),
                })
                .collect();
            let plan = plan_retention(&candidates, budget).unwrap();
            let e = &v["expected"];
            let expected: Vec<(String, String, i64)> = e["retirements"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    (
                        r["id"].as_str().unwrap().to_owned(),
                        r["reason"].as_str().unwrap().to_owned(),
                        r["bytes"].as_i64().unwrap(),
                    )
                })
                .collect();
            let actual: Vec<(String, String, i64)> = plan
                .retirements
                .iter()
                .map(|r| (r.id.clone(), r.reason.name().to_owned(), r.bytes))
                .collect();
            assert_eq!(actual, expected, "vector {n}");
            assert_eq!(
                plan.remaining_items as i64,
                e["remaining_items"].as_i64().unwrap(),
                "vector {n}"
            );
            assert_eq!(
                plan.remaining_bytes,
                e["remaining_bytes"].as_i64().unwrap(),
                "vector {n}"
            );
            assert_eq!(
                plan.over_budget_with_pinned_only,
                e["over_budget_with_pinned_only"].as_bool().unwrap(),
                "vector {n}"
            );
        }
    }

    #[test]
    fn never_retires_pinned_items() {
        let items: Vec<Candidate> = (0..5)
            .map(|i| Candidate {
                id: format!("p{i}"),
                bytes: 1 << 20,
                sort_at_ms: i,
                pinned: true,
                backed_up_to_both: true,
            })
            .collect();
        let plan = plan_retention(&items, Budget::new(1, 1 << 20, None, 0)).unwrap();
        assert!(plan.retirements.is_empty());
        assert!(plan.over_budget_with_pinned_only);
    }
}
