//! 代币解锁与通胀数据（研究页「基本面」）：从 CoinMarketCap 等来源读取解锁计划，结合本地规则估算流通增长。

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use reqwest::Url;
use serde_json::{json, Value};

use crate::binance::number;
use crate::holders::save_snapshot;
use crate::markets::{Cache, Instrument, Markets, Snapshot};
use crate::now_ms;
use crate::coins::{coin_symbol, positive, Research};

mod events;

pub use events::*;

const DAY: i64 = 86_400_000;
const RETRY: i64 = 6 * 3_600_000;
const CACHE_VERSION: i64 = 4;
const CMC: &str = "https://api.coinmarketcap.com/data-api/v3";

pub struct Unlocks {
    markets: Arc<Markets>,
    issuance: Value,
    staking: Value,
    reviewed: Value,
    cache: Cache<String, Value>,
}

impl Unlocks {
    pub fn new(markets: Arc<Markets>) -> crate::store::Result<Self> {
        Ok(Self {
            markets,
            issuance: serde_json::from_str(include_str!("../../lib/coin-issuance-rules.json"))?,
            staking: serde_json::from_str(include_str!("../../lib/coin-staking-rules.json"))?,
            reviewed: serde_json::from_str(include_str!("../../scripts/reviewed-unlocks.json"))?,
            cache: Cache::new(),
        })
    }

    pub async fn read(
        &self,
        research: &Research,
        pair: &Instrument,
        seed: &Value,
        stored: &Value,
        preferred: Option<&str>,
        fallback: Option<&str>,
    ) -> (Value, Option<String>) {
        let start = now_ms();
        let contract = &pair.id;
        let base = self.tokenomics(contract, start, seed, stored);
        if base["kind"] == "mining" || base["kind"] == "staking" {
            return (base, text(&seed["geckoId"]));
        }
        let entry = self.cache.entry(contract.clone()).await;
        let mut cache = entry.lock().await;
        let file = Path::new(".cache/unlocks").join(format!("{}.json", safe_file_name(contract)));
        let mut saved = cache
            .as_ref()
            .map(|entry| entry.value.clone())
            .or_else(|| {
                std::fs::read(&file)
                    .ok()
                    .and_then(|file| serde_json::from_slice::<Value>(&file).ok())
            })
            .unwrap_or_default();
        let attempted = saved["attemptedAt"].as_i64().unwrap_or_default();
        let version = saved["version"].as_i64();
        let clean = matches!(version, Some(1..=CACHE_VERSION))
            && saved["attemptedAt"].is_number()
            && (saved["row"].is_null()
                || saved["row"]["symbol"].is_string()
                    && saved["row"]["events"].as_array().is_some_and(|events| {
                        events
                            .iter()
                            .all(|row| row["time"].is_number() && row["allocations"].is_array())
                    }));
        let seed_updated = seed["updatedAt"]
            .as_i64()
            .or_else(|| stored["generatedAt"].as_i64())
            .unwrap_or_default();
        if !clean
            || (!seed.is_null()
                && saved["row"]["updatedAt"].as_i64().unwrap_or(attempted) < seed_updated)
        {
            saved = Value::Null;
        }
        let prior = if saved["row"].is_object() {
            &saved["row"]
        } else {
            seed
        };
        let tokenomics = self.tokenomics(contract, start, prior, stored);
        let history_checked = if saved["row"].is_object() {
            saved["version"] == CACHE_VERSION
        } else {
            seed["recentUnlocks"].is_array()
        };
        if history_checked
            && complete(&tokenomics)
            && start - tokenomics["updatedAt"].as_i64().unwrap_or_default() < DAY
            || saved["version"] == CACHE_VERSION && start - attempted < RETRY
        {
            return (tokenomics, text(&prior["geckoId"]));
        }
        let id = preferred
            .or_else(|| prior["geckoId"].as_str())
            .or_else(|| seed["geckoId"].as_str())
            .or(fallback);
        let fresh = if let Some(id) = id.filter(|id| safe_asset(id)) {
            self.refresh(research, id, coin_symbol(pair), prior, start)
                .await
        } else {
            None
        };
        let row = fresh.or_else(|| saved.get("row").cloned().filter(Value::is_object));
        let mut snapshot = json!({"version":CACHE_VERSION,"attemptedAt":start});
        if let Some(row) = row.as_ref() {
            snapshot["row"] = row.clone();
        }
        let _ = save_snapshot(&file, &snapshot);
        *cache = Some(Snapshot {
            value: snapshot,
            until: start + RETRY,
        });
        let row = row.as_ref().unwrap_or(seed);
        (
            self.tokenomics(contract, start, row, stored),
            text(&row["geckoId"]),
        )
    }

    fn tokenomics(&self, contract: &str, now: i64, row: &Value, stored: &Value) -> Value {
        let rule = &self.issuance[contract];
        let staking = &self.staking[contract];
        let denominator = row["percentageSupply"].as_f64();
        let locked = row["lockedAmount"].as_f64().filter(|amount| {
            *amount >= 0.0
                && denominator.is_none_or(|base| base <= 0.0 || *amount <= base * (1.0 + 1e-7))
        });
        let mut events = if let Some(events) = row["events"].as_array() {
            events.clone()
        } else if row["time"].is_number() {
            vec![row.clone()]
        } else {
            Vec::new()
        };
        events.retain(|event| {
            event["time"].as_i64().is_some_and(|time| time > now)
                && (event["timeKind"] != "interval-estimate"
                    || event["periodStart"]
                        .as_i64()
                        .is_some_and(|time| time >= now))
        });
        events.sort_by_key(event_time);
        let with_percentage = |mut event: Value| {
            if event["timeKind"].is_null() {
                event["timeKind"] = json!("scheduled");
            }
            event["supplyPercentage"] = json!(event["amount"]
                .as_f64()
                .zip(denominator.filter(|supply| *supply > 0.0))
                .map(|(amount, supply)| amount / supply * 100.0));
            event
        };
        let upcoming: Vec<_> = events
            .iter()
            .take(3)
            .cloned()
            .map(with_percentage)
            .collect();
        let next_cliff = if upcoming.iter().any(|event| event["mechanism"] == "cliff") {
            None
        } else {
            events.iter().find(|event| event["mechanism"] == "cliff")
        };
        let anchor = &stored["blockHeights"][contract];
        let mining = if rule.is_object() {
            mining(rule, anchor)
        } else {
            None
        };
        let recent = if rule.is_object() || staking.is_object() {
            Vec::new()
        } else {
            recent_unlocks(
                stored_events(row).chain(stored_events(&stored["contracts"][contract])),
                now,
            )
            .into_iter()
            .map(with_percentage)
            .collect::<Vec<_>>()
        };
        let kind = if rule.is_object() {
            "mining"
        } else if staking.is_object() {
            "staking"
        } else if row["events"]
            .as_array()
            .is_some_and(|events| !events.is_empty())
            || row["time"].is_number()
            || !row["lockedAmount"].is_null()
            || !recent.is_empty()
        {
            "vesting"
        } else {
            "unknown"
        };
        let value = |field: &str| {
            rule.get(field)
                .or_else(|| staking.get(field))
                .or_else(|| row.get(field))
                .cloned()
                .unwrap_or_default()
        };
        let mut result = json!({"symbol":value("symbol").as_str().unwrap_or_else(||contract.strip_suffix("USDT").unwrap_or(contract)),
            "kind":kind,"lockedAmount":locked,"maxSupply":value("maxSupply"),"supplyLimit":match kind{"mining"=>"capped","staking"=>"unlimited",_=>row["supplyLimit"].as_str().unwrap_or("unknown")},
            "percentageSupply":denominator,"percentageBasis":row["percentageBasis"],"events":upcoming,"recentUnlocks":recent,"mining":mining,
            "staking":staking.is_object().then(||json!({"mechanism":"proof-of-stake","recipients":staking["recipients"],"hasFixedHalving":false,
                "hasFeeBurn":staking["hasFeeBurn"],"dailyIssuance":null,"dailyBurn":null,"dailyNetIssuance":null})),
            "sourceName":value("sourceName").as_str().unwrap_or_default(),"sourceUrl":value("sourceUrl").as_str().unwrap_or_default(),
            "updatedAt":anchor["time"].as_i64().filter(|_|rule.is_object()).or_else(||staking["reviewedAt"].as_i64()).or_else(||row["updatedAt"].as_i64()).or_else(||stored["generatedAt"].as_i64())});
        if let Some(next) = next_cliff {
            result["nextCliff"] = next.clone();
        }
        result
    }

    async fn refresh(
        &self,
        research: &Research,
        id: &str,
        base: &str,
        prior: &Value,
        now: i64,
    ) -> Option<Value> {
        let symbol = token_symbol(base);
        let (cmc, llama, tokenomist) = tokio::join!(
            self.cmc(research, id, base, &symbol, now),
            self.llama(research, id, &symbol),
            self.tokenomist(research, id, &symbol, now)
        );
        let reviewed = self
            .reviewed
            .get(id)
            .filter(|row| row["symbol"] == symbol)
            .cloned()
            .unwrap_or_default();
        let reviewed_events = reviewed["events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|event| {
                let mut parsed = cliff(
                    event["sourceName"].as_str()?,
                    event["sourceUrl"].as_str()?,
                    &symbol,
                    date(&event["date"])?,
                    positive(&event["amount"])?,
                    event["allocations"]
                        .as_array()?
                        .iter()
                        .filter_map(|row| {
                            allocation(row["name"].as_str()?, positive(&row["amount"])?)
                        })
                        .collect(),
                )?;
                if let Some(note) = event.get("note") {
                    parsed["note"] = note.clone();
                }
                if let Some(checks) = event.get("sourceChecks") {
                    parsed["sourceChecks"] = checks.clone();
                }
                if let Some(mechanism) = event.get("mechanism") {
                    parsed["mechanism"] = mechanism.clone();
                }
                Some(parsed)
            });
        let cmc_events = cmc
            .as_ref()
            .and_then(|row| row["events"].as_array())
            .cloned()
            .unwrap_or_default();
        let candidates: Vec<_> = llama
            .clone()
            .unwrap_or_default()
            .into_iter()
            .chain(reviewed_events)
            .chain(tokenomist.clone().unwrap_or_default())
            .chain(cmc_events.clone())
            .collect();
        let recent = recent_unlocks(
            candidates.iter()
                .chain(cmc.iter().flat_map(stored_events))
                .chain(stored_events(prior)),
            now,
        );
        let has_history = candidates.iter().any(|event| completed(event, now));
        let events = merge(candidates, now);
        if cmc.is_none() && events.is_empty() && !has_history {
            return None;
        }
        let fresh_groups: HashSet<_> = events
            .iter()
            .map(|event| {
                (
                    event["sourceName"].as_str().unwrap_or_default().to_owned(),
                    group(event),
                )
            })
            .collect();
        let previous = prior["events"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let carried = previous
            .iter()
            .filter(|event| {
                let name = event["sourceName"].as_str().unwrap_or_default();
                let unavailable = match name {
                    "DefiLlama" => llama.is_none(),
                    "Tokenomist" => tokenomist.is_none(),
                    "CoinMarketCap" => cmc.as_ref().is_none_or(|row| {
                        cmc_events.is_empty() && row["lockedAmount"].as_f64() != Some(0.0)
                    }),
                    _ => false,
                };
                unavailable && !fresh_groups.contains(&(name.to_owned(), group(event)))
            })
            .cloned();
        let had_events = !events.is_empty();
        let releases: Vec<_> = merge(events.into_iter().chain(carried).collect(), now)
            .into_iter()
            .map(|mut event| {
                if event["allocationComplete"] != true {
                    if let Some(stored) = previous.iter().find(|prior| {
                        prior["allocationComplete"] == true
                            && ["sourceName", "time", "mechanism", "amount"]
                                .iter()
                                .all(|field| prior[*field] == event[*field])
                    }) {
                        event["allocationComplete"] = json!(true);
                        event["allocations"] = stored["allocations"].clone();
                    }
                }
                event
            })
            .collect();
        let cap = positive(&reviewed["maxSupply"]);
        let metadata = cmc.as_ref().unwrap_or(prior);
        let supply = if cap.is_some() {
            &reviewed
        } else if cmc
            .as_ref()
            .is_some_and(|row| !row["percentageSupply"].is_null())
        {
            cmc.as_ref().unwrap_or(prior)
        } else if prior.is_object() {
            prior
        } else if metadata.is_object() {
            metadata
        } else {
            releases.first().unwrap_or(&reviewed)
        };
        Some(
            json!({"symbol":symbol,"geckoId":id,"cmcSlug":metadata["cmcSlug"],"lockedAmount":cmc.as_ref().and_then(|row|row["lockedAmount"].as_f64()).or_else(||prior["lockedAmount"].as_f64()),
            "maxSupply":supply["maxSupply"],"supplyLimit":if cap.is_some(){"capped"}else{supply["supplyLimit"].as_str().unwrap_or("unknown")},
            "percentageSupply":cap.or_else(||supply["percentageSupply"].as_f64()),"percentageBasis":if cap.is_some(){json!("maxSupply")}else{supply["percentageBasis"].clone()},
            "events":releases,"recentUnlocks":recent,"sourceName":supply["sourceName"],"sourceUrl":supply["sourceUrl"],
            "updatedAt":if !releases.is_empty()&&!had_events{prior["updatedAt"].as_i64().unwrap_or(now)}else{now}}),
        )
    }

    async fn cmc(
        &self,
        research: &Research,
        id: &str,
        base: &str,
        symbol: &str,
        now: i64,
    ) -> Option<Value> {
        let slug = research.slug(id);
        let response = self
            .markets
            .http(CMC, "cryptocurrency/detail", &[("slug", slug)])
            .await
            .ok()?;
        let row = &response["data"];
        let advertised = row["symbol"].as_str()?;
        if row["slug"] != slug
            || response["status"]["error_code"] != 0 && response["status"]["error_code"] != "0"
            || (!advertised.eq_ignore_ascii_case(base) && !advertised.eq_ignore_ascii_case(symbol))
        {
            return None;
        }
        let stats = &row["statistics"];
        let max = positive(&stats["maxSupply"]);
        let total = positive(&stats["totalSupply"]);
        let supply = if row["isInfiniteMaxSupply"] == 1 {
            "unlimited"
        } else if max.is_some() {
            "capped"
        } else {
            "unknown"
        };
        let info = &row["tokenUnlockLatest"];
        let locked = info["tokenLockedAmount"]
            .as_f64()
            .filter(|amount| *amount >= 0.0);
        let source = format!("https://coinmarketcap.com/currencies/{slug}/#token-unlocks");
        let mut events = parse_scheduled(info, &advertised.to_uppercase(), &source, now);
        let has_future = !events.is_empty() || locked.is_some_and(|locked| locked > 0.0);
        let mut history = Vec::new();
        if has_future || locked.is_some() {
            if let Some(id) = row["id"].as_u64() {
                let id = id.to_string();
                let (month, year) = tokio::join!(
                    self.curve(&id, "1M", advertised, &source),
                    self.curve(&id, "1Y", advertised, &source)
                );
                let mut estimates: Vec<_> = month.into_iter().chain(year).collect();
                estimates.sort_by_key(event_time);
                for event in estimates {
                    if event_time(&event) <= now {
                        history.push(event);
                        continue;
                    }
                    if !has_future {
                        break;
                    }
                    let cutoff = events.last().map(event_time).unwrap_or(now);
                    if event["periodStart"].as_i64().unwrap_or_default() < cutoff {
                        continue;
                    }
                    events.push(event);
                    if events.len() >= 3 {
                        break;
                    }
                }
            }
        }
        Some(
            json!({"symbol":advertised,"geckoId":id,"cmcSlug":slug,"updatedAt":now,"lockedAmount":locked,"maxSupply":max,
            "supplyLimit":supply,"percentageSupply":max.or(total),"percentageBasis":max.map(|_|"maxSupply").or(total.map(|_|"totalSupply")),
            "events":events,"recentUnlocks":history,"sourceUrl":source,"sourceName":"CoinMarketCap"}),
        )
    }

    async fn curve(
        &self,
        id: &str,
        range: &str,
        symbol: &str,
        source: &str,
    ) -> Vec<Value> {
        let result = self
            .markets
            .http(
                CMC,
                "token-unlock/historical",
                &[("cryptoId", id), ("range", range)],
            )
            .await
            .unwrap_or_default();
        if result["status"]["error_code"] != 0 && result["status"]["error_code"] != "0" {
            return Vec::new();
        }
        let mut points = BTreeMap::<i64, BTreeMap<String, (f64, Value)>>::new();
        for row in result["data"]["tokenHistory"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(((time, amount), name)) = date(&row["time"])
                .zip(number(&row["amount"]).filter(|amount| *amount >= 0.0))
                .zip(
                    row["allocationName"]
                        .as_str()
                        .filter(|name| !name.is_empty()),
                )
            {
                points
                    .entry(time)
                    .or_default()
                    .insert(name.into(), (amount, row["version"].clone()));
            }
        }
        let points: Vec<_> = points.into_iter().collect();
        points.windows(2).filter_map(|pair|{
            let [(start,previous),(time,current)]=pair else{return None;};
            if current.len()!=previous.len(){return None;}
            let mut allocations=Vec::new();let mut total=0.0;
            for (name,(amount,version)) in current{
                let (old,prior_version)=previous.get(name)?;
                if *version!=*prior_version||amount<old{return None;}
                let amount=amount-old;if amount>1e-6{allocations.push(allocation(name,amount)?);total+=amount;}
            }
            (!allocations.is_empty()).then(||json!({"symbol":symbol,"time":time,"periodStart":start,"timeKind":"interval-estimate",
                "amount":total,"allocations":allocations,"allocationComplete":true,"mechanism":null,"sourceName":"CoinMarketCap","sourceUrl":source}))
        }).collect()
    }

    async fn llama(&self, research: &Research, id: &str, symbol: &str) -> Option<Vec<Value>> {
        let key = std::env::var("DEFILLAMA_API_KEY")
            .ok()
            .filter(|key| !key.is_empty())?;
        let mut url = Url::parse("https://pro-api.llama.fi").ok()?;
        url.path_segments_mut()
            .ok()?
            .extend([key.as_str(), "api", "emission", id]);
        let response = research.public_json(url, None).await.ok()?;
        let body = &response["body"];
        if body["gecko_id"] != id {
            return None;
        }
        let source = format!("https://defillama.com/unlocks/{id}");
        Some(
            body["metadata"]["unlockEvents"]
                .as_array()?
                .iter()
                .filter_map(|row| {
                    cliff(
                        "DefiLlama",
                        &source,
                        symbol,
                        row["timestamp"].as_i64()?.checked_mul(1000)?,
                        positive(&row["summary"]["totalTokensCliff"])?,
                        row["cliffAllocations"]
                            .as_array()?
                            .iter()
                            .filter_map(|item| {
                                allocation(item["recipient"].as_str()?, positive(&item["amount"])?)
                            })
                            .collect(),
                    )
                })
                .collect(),
        )
    }

    async fn tokenomist(
        &self,
        research: &Research,
        id: &str,
        symbol: &str,
        now: i64,
    ) -> Option<Vec<Value>> {
        let key = std::env::var("TOKENOMIST_API_KEY")
            .ok()
            .filter(|key| !key.is_empty())?;
        let start = DateTime::<Utc>::from_timestamp_millis(now)?
            .format("%Y-%m-%d")
            .to_string();
        let mut url = Url::parse("https://api.unlocks.app/v4/unlock/events").ok()?;
        url.query_pairs_mut()
            .append_pair("tokenId", id)
            .append_pair("start", &start);
        let response = research
            .public_json(url, Some(("x-api-key", &key)))
            .await
            .ok()?;
        let rows = response["data"].as_array()?;
        if response["status"] != true
            || rows.iter().any(|row| {
                !row["tokenSymbol"]
                    .as_str()
                    .is_some_and(|reported| reported.eq_ignore_ascii_case(symbol))
            })
        {
            return None;
        }
        let source = format!("https://tokenomist.ai/{id}");
        Some(
            rows.iter()
                .filter_map(|row| {
                    let cliff_row = &row["cliffUnlocks"];
                    let details = cliff_row["allocationBreakdown"].as_array()?;
                    if details.is_empty()
                        || details.iter().any(|item| {
                            !matches!(
                                item["unlockPrecision"].as_str(),
                                Some("second" | "minute" | "hour" | "day")
                            )
                        })
                    {
                        return None;
                    }
                    cliff(
                        "Tokenomist",
                        &source,
                        symbol,
                        date(&row["unlockDate"])?,
                        positive(&cliff_row["cliffAmount"])?,
                        details
                            .iter()
                            .filter_map(|item| {
                                allocation(
                                    item["allocationName"].as_str()?,
                                    positive(&item["cliffAmount"])?,
                                )
                            })
                            .collect(),
                    )
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binance::Binance;

    #[test]
    fn exposes_two_completed_releases_with_allocations_and_keeps_future_releases() {
        let now = 10 * DAY;
        let release = |time| {
            cliff(
                "Source",
                "url",
                "TOKEN",
                time,
                25.0,
                vec![allocation("Investors", 25.0).unwrap()],
            )
            .unwrap()
        };
        let mut overlapping = release(now + DAY);
        overlapping["timeKind"] = json!("interval-estimate");
        overlapping["periodStart"] = json!(now - DAY);
        let mut archived = release(now);
        archived["amount"] = json!(25);
        let row = json!({"symbol":"TOKEN","percentageSupply":100.0,
            "events":[release(now - 3 * DAY), release(now + 2 * DAY), release(now), overlapping],
            "recentUnlocks":[archived]});
        let stored = json!({"contracts":{"TOKENUSDT":release(now - DAY)}});
        let unlocks = Unlocks::new(Arc::new(Markets::new(Arc::new(Binance::new())).unwrap())).unwrap();
        let result = unlocks.tokenomics("TOKENUSDT", now, &row, &stored);
        let past = result["recentUnlocks"].as_array().unwrap();
        assert_eq!(
            past.iter().map(event_time).collect::<Vec<_>>(),
            [now, now - DAY]
        );
        assert_eq!(past[0]["supplyPercentage"], 25.0);
        assert_eq!(past[0]["allocations"][0]["name"], "Investors");
        assert_eq!(result["events"].as_array().unwrap().len(), 1);
        assert_eq!(event_time(&result["events"][0]), now + 2 * DAY);
    }

    #[test]
    fn keeps_independent_release_types_and_records_source_disagreement() {
        let time = 9 * DAY;
        let disputed = cliff("Source A", "a", "TOKEN", time, 100.0, Vec::new()).unwrap();
        let agreed = cliff(
            "Source B",
            "b",
            "TOKEN",
            time,
            80.0,
            vec![allocation("Investors", 80.0).unwrap()],
        )
        .unwrap();
        let another = cliff("Source C", "c", "TOKEN", time, 80.0, Vec::new()).unwrap();
        let mut linear = agreed.clone();
        linear["mechanism"] = json!("linear");
        let merged = merge(vec![disputed, agreed, another, linear], time - DAY);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["amount"], json!(80.0));
        assert_eq!(merged[0]["sourceName"], "Source B");
        assert_eq!(merged[0]["sourceChecks"][0]["agrees"], false);
        assert_eq!(merged[1]["mechanism"], "linear");
    }

    #[test]
    fn splits_an_exact_mixed_schedule_by_mechanism() {
        let information = json!({"nextUnlocked":{"date":9000,"tokenAmount":110},"nextUnlockedDetail":[
            {"allocationName":"Seed round","tokenAmount":100,"vestingType":"cliff"},
            {"allocationName":"Airdrop","tokenAmount":10,"vestingType":"linear"}
        ]});
        let releases = parse_scheduled(&information, "TOKEN", "url", 1000);
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0]["amount"], json!(100.0));
        assert_eq!(releases[0]["allocations"][0]["group"], "insiders");
        assert_eq!(releases[1]["amount"], json!(10.0));
    }
}
