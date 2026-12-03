//! 解锁事件的解析与合并：把各数据源的解锁计划整理成统一格式、按时间合并去重、识别悬崖解锁和分配类别（纯计算）。

use super::*;

pub(super) fn parse_scheduled(row: &Value, symbol: &str, source: &str, now: i64) -> Vec<Value> {
    let Some((time, amount)) = positive(&row["nextUnlocked"]["date"])
        .filter(|time| *time > now as f64 && *time <= 8.64e15)
        .zip(positive(&row["nextUnlocked"]["tokenAmount"]))
    else {
        return Vec::new();
    };
    let details = row["nextUnlockedDetail"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut allocations=details.iter().filter_map(|detail|{
        let name=detail["allocationName"].as_str()?.trim();
        (!name.is_empty()).then(||json!({"name":name,"amount":positive(&detail["tokenAmount"]),"group":allocation_group(name)}))
    }).collect::<Vec<_>>();
    let total: f64 = allocations
        .iter()
        .filter_map(|row| row["amount"].as_f64())
        .sum();
    let tolerance = (amount * 1e-7).max(1e-7);
    let known = !allocations.is_empty() && allocations.iter().all(|row| !row["amount"].is_null());
    let complete = known && (amount - total).abs() <= tolerance;
    if total > amount + tolerance {
        allocations.clear();
    } else if known && amount - total > tolerance {
        allocations.push(json!({"name":"分配用途未披露","amount":amount-total,"group":"other"}));
    }
    let kinds: Vec<_> = details
        .iter()
        .map(|row| {
            row["vestingType"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_lowercase()
        })
        .collect();
    let kind_set: HashSet<_> = kinds.iter().map(String::as_str).collect();
    let event = |amount, mechanism: Option<&str>, allocations: Vec<Value>| {
        json!({"symbol":symbol,"time":time as i64,"amount":amount,
        "timeKind":"scheduled","mechanism":mechanism,"allocationComplete":complete,"allocations":allocations,"sourceUrl":source,"sourceName":"CoinMarketCap"})
    };
    if complete
        && allocations.len() == details.len()
        && kind_set.len() == 2
        && kind_set.contains("cliff")
        && kind_set.contains("linear")
    {
        return ["cliff", "linear"]
            .map(|kind| {
                let matches: Vec<_> = allocations
                    .iter()
                    .zip(&kinds)
                    .filter(|(_, value)| *value == kind)
                    .map(|(row, _)| row.clone())
                    .collect();
                event(
                    matches
                        .iter()
                        .filter_map(|row| row["amount"].as_f64())
                        .sum(),
                    Some(kind),
                    matches,
                )
            })
            .to_vec();
    }
    let kind = kind_set.into_iter().next().filter(|kind| {
        kinds.iter().all(|item| item == kind) && matches!(*kind, "cliff" | "linear")
    });
    vec![event(amount, kind, allocations)]
}

pub(super) fn stored_events(row: &Value) -> impl Iterator<Item = &Value> {
    row["events"]
        .as_array()
        .into_iter()
        .flatten()
        .chain((row["events"].is_null() && row["time"].is_number()).then_some(row))
        .chain(row["recentUnlocks"].as_array().into_iter().flatten())
}

pub(super) fn completed(event: &Value, now: i64) -> bool {
    let time = event_time(event);
    time > 0
        && time <= now
        && positive(&event["amount"]).is_some()
        && (event["timeKind"] != "interval-estimate"
            || event["periodStart"]
                .as_i64()
                .is_some_and(|start| start < time))
}

pub(super) fn recent_unlocks<'a>(events: impl Iterator<Item = &'a Value>, now: i64) -> Vec<Value> {
    let candidates = events.filter(|event| completed(event, now)).cloned();
    let mut recent = merge_releases(candidates, true);
    recent.sort_by_key(|event| Reverse(event_time(event)));
    recent.truncate(2);
    recent
}

pub(super) fn merge(events: Vec<Value>, now: i64) -> Vec<Value> {
    let upcoming = events.into_iter().filter(|event| {
        event_time(event) > now
            && (event["timeKind"] != "interval-estimate"
                || event["periodStart"]
                    .as_i64()
                    .is_some_and(|start| start >= now))
    });
    merge_releases(upcoming, false)
}

pub(super) fn merge_releases(events: impl Iterator<Item = Value>, historical: bool) -> Vec<Value> {
    let mut groups = HashMap::<(i64, String), Vec<Value>>::new();
    let mut estimates = Vec::new();
    for event in events {
        let Some(amount) = positive(&event["amount"]) else {
            continue;
        };
        if event["timeKind"] == "interval-estimate" {
            estimates.push(event);
            continue;
        }
        let group = groups.entry(group(&event)).or_default();
        let duplicate = group.iter_mut().find(|prior| {
            ["sourceName", "time"]
                .iter()
                .all(|field| prior[*field] == event[*field])
                && if historical {
                    positive(&prior["amount"]) == Some(amount)
                } else {
                    prior["amount"] == event["amount"] && prior["allocations"] == event["allocations"]
                }
        });
        if let Some(prior) = duplicate {
            if historical && prior["allocationComplete"] != true && event["allocationComplete"] == true {
                *prior = event;
            }
        } else {
            group.push(event);
        }
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by(|left, right| left.0.cmp(&right.0));
    let mut results = Vec::new();
    for (_, group) in groups {
        let names = group
            .iter()
            .filter_map(|row| row["sourceName"].as_str())
            .collect::<HashSet<_>>();
        if names.len() < group.len() {
            let preferred = group[0]["sourceName"].clone();
            results.extend(
                group
                    .into_iter()
                    .filter(|row| row["sourceName"] == preferred),
            );
            continue;
        }
        let votes: Vec<_> = group
            .iter()
            .map(|event| group.iter().filter(|other| agrees(event, other)).count())
            .collect();
        let best = votes.iter().copied().max().unwrap_or_default();
        let preferred = votes
            .iter()
            .position(|vote| *vote == best)
            .unwrap_or_default();
        let winner = group
            .iter()
            .enumerate()
            .position(|(index, event)| {
                votes[index] == best
                    && event["allocationComplete"] == true
                    && agrees(event, &group[preferred])
            })
            .unwrap_or(preferred);
        let mut event = group[winner].clone();
        if group.len() > 1 {
            let mut checks = event["sourceChecks"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for (index, other) in group.iter().enumerate() {
                if index != winner {
                    if historical {
                        checks.retain(|check| check["sourceName"] != other["sourceName"]);
                    }
                    checks.push(json!({"sourceName":other["sourceName"],"sourceUrl":other["sourceUrl"],
                        "amount":other["amount"],"agrees":agrees(&event,other)}));
                }
            }
            event["sourceChecks"] = json!(checks);
        }
        results.push(event);
    }
    if historical {
        estimates.sort_by_key(|event| {
            (Reverse(event_time(event)), Reverse(event["periodStart"].as_i64()))
        });
    } else {
        estimates.sort_by_key(event_time);
    }
    for estimate in estimates {
        let start = estimate["periodStart"].as_i64().unwrap_or_default();
        if !results.iter().any(|event| {
            event_time(event) > start
                && event["periodStart"]
                    .as_i64()
                    .unwrap_or_else(|| event_time(event))
                    <= event_time(&estimate)
        }) {
            results.push(estimate);
        }
    }
    results.sort_by_key(event_time);
    results
}

pub(super) fn cliff(
    provider: &str,
    source: &str,
    symbol: &str,
    time: i64,
    amount: f64,
    allocations: Vec<Value>,
) -> Option<Value> {
    if time > 8_640_000_000_000_000 || amount <= 0.0 {
        return None;
    }
    let subtotal: f64 = allocations
        .iter()
        .filter_map(|row| row["amount"].as_f64())
        .sum();
    let tolerance = amount * 1e-7;
    let complete = !allocations.is_empty() && (subtotal - amount).abs() <= tolerance;
    Some(
        json!({"sourceName":provider,"sourceUrl":source,"symbol":symbol,"time":time,"amount":amount,"timeKind":"scheduled","mechanism":"cliff",
        "allocations":if subtotal<=amount+tolerance{allocations}else{Vec::new()},"allocationComplete":complete}),
    )
}

pub(super) fn allocation(name: &str, amount: f64) -> Option<Value> {
    (!name.trim().is_empty() && amount.is_finite() && amount > 0.0)
        .then(|| json!({"name":name,"amount":amount,"group":allocation_group(name)}))
}
pub(super) fn allocation_group(name: &str) -> &'static str {
    let lower = name.to_lowercase();
    let words: Vec<_> = lower
        .split(|letter: char| !letter.is_ascii_alphanumeric() && letter != '_')
        .filter(|word| !word.is_empty())
        .collect();
    if words.iter().any(|word| {
        matches!(
            *word,
            "foundation" | "treasury" | "dao" | "ecosystem" | "liquidity" | "staking" | "reserve"
        )
    }) || words.windows(2).any(|pair| pair == ["market", "maker"])
    {
        "other"
    } else if words.iter().any(|word| {
        matches!(
            *word,
            "team"
                | "founder"
                | "founders"
                | "advisor"
                | "advisors"
                | "adviser"
                | "advisers"
                | "investor"
                | "investors"
                | "contributor"
                | "contributors"
                | "employee"
                | "employees"
        )
    }) || words
        .windows(2)
        .any(|pair| matches!(pair, ["private" | "seed", "sale" | "round"]))
    {
        "insiders"
    } else if words
        .iter()
        .any(|word| matches!(*word, "user" | "users" | "airdrop"))
        || words.windows(2).any(|pair| {
            matches!(
                pair,
                ["public" | "community", "sale"] | ["individual", "wallets"]
            )
        })
    {
        "users"
    } else {
        "other"
    }
}
pub(super) fn event_time(event: &Value) -> i64 {
    event["time"].as_i64().unwrap_or_default()
}
pub(super) fn group(event: &Value) -> (i64, String) {
    (
        event_time(event).div_euclid(DAY),
        event["mechanism"].as_str().unwrap_or("unknown").into(),
    )
}
pub(super) fn agrees(first: &Value, second: &Value) -> bool {
    let a = first["amount"].as_f64().unwrap_or_default();
    let b = second["amount"].as_f64().unwrap_or_default();
    (a - b).abs() <= a.max(b) * 0.01
}
pub fn date(value: &Value) -> Option<i64> {
    let value = value.as_str()?;
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
                .map(|date| date.and_utc().timestamp_millis())
        })
}
pub(super) fn safe_asset(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}
pub(super) fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}
pub(super) fn safe_file_name(contract: &str) -> String {
    let mut escaped = String::new();
    for byte in contract.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            escaped.push(char::from(byte));
        } else {
            escaped.push_str(&format!("%{byte:02X}"));
        }
    }
    escaped
}
pub(super) fn token_symbol(symbol: &str) -> String {
    let upper = symbol.to_uppercase();
    for prefix in ["1000000", "100000", "10000", "1000"] {
        if let Some(rest) = upper
            .strip_prefix(prefix)
            .filter(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_uppercase))
        {
            return rest.to_owned();
        }
    }
    upper
}
pub(super) fn complete(data: &Value) -> bool {
    if data["lockedAmount"].is_null() || data["supplyLimit"] == "unknown" {
        return false;
    }
    let events = data["events"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    data["lockedAmount"].as_f64() == Some(0.0) && events.is_empty() && data["nextCliff"].is_null()
        || !data["percentageSupply"].is_null()
            && events.len() == 3
            && events
                .iter()
                .all(|event| event["allocationComplete"] == true)
            && (data["nextCliff"].is_null() || data["nextCliff"]["allocationComplete"] == true)
}
pub(super) fn mining(rule: &Value, anchor: &Value) -> Option<Value> {
    let interval = rule["halvingInterval"]
        .as_i64()
        .filter(|value| *value > 0)?;
    let block_seconds = rule["targetBlockSeconds"]
        .as_i64()
        .filter(|value| *value > 0)?;
    let height = anchor["height"].as_i64()?;
    let epoch = height.div_euclid(interval);
    let initial = positive(&rule["initialBlockReward"])?;
    let reward = |epoch: i64| {
        if epoch >= 64 {
            0.0
        } else {
            (initial * 1e8 / 2.0_f64.powi(epoch as i32)).floor() / 1e8
        }
    };
    let next_height = (epoch + 1) * interval;
    Some(
        json!({"blockHeight":height,"heightSourceUrl":anchor["sourceUrl"],"blockReward":reward(epoch),
        "estimatedDailyIssuance":reward(epoch)*86400.0/block_seconds as f64,"nextHalvingHeight":next_height,
        "estimatedHalvingTime":anchor["time"].as_i64()?+(next_height-height)*block_seconds*1_000,"nextBlockReward":reward(epoch+1),
        "nextEstimatedDailyIssuance":reward(epoch+1)*86400.0/block_seconds as f64}),
    )
}
