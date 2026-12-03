//! 读取估算需要的数据：币安保证金档位、未平仓量、标记价和成交历史，以及市值，带缓存和并发限制。

use super::*;

#[derive(Clone)]
pub(super) struct Older {
    from: i64,
    before: i64,
    points: Vec<Interest>,
    bars: Vec<Bar>,
}

#[derive(Default)]
pub(super) struct Margins {
    profiles: HashMap<String, MarginProfile>,
    next_attempt: i64,
}

pub struct Loader {
    markets: Arc<Markets>,
    research: Arc<Research>,
    profiles: Mutex<Margins>,
    capital: Cache<String, Option<Value>>,
    older: Cache<String, Older>,
    recent_interest: Cache<String, Vec<Interest>>,
    levels: Cache<String, Value>,
    calibration: Arc<Calibration>,
    slots: Arc<tokio::sync::Semaphore>,
}

impl Loader {
    pub fn new(markets: Arc<Markets>, research: Arc<Research>) -> crate::store::Result<Self> {
        let calibration =
            serde_json::from_str(include_str!("../../../lib/binance-position-calibration.json"))?;
        Ok(Self {
            markets,
            research,
            profiles: Mutex::new(Margins::default()),
            capital: Cache::new(),
            older: Cache::new(),
            recent_interest: Cache::new(),
            levels: Cache::new(),
            calibration: Arc::new(calibration),
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
        })
    }

    pub async fn levels(&self, pair: &Instrument) -> Result<Value, LoadError> {
        let entry = self.levels.entry(pair.id.clone()).await;
        let mut cache = entry.lock().await;
        if let Some(saved) = cache.as_ref().filter(|saved| saved.until > now_ms()) {
            return Ok(saved.value.clone());
        }
        let input = self.load(pair).await?;
        let slot = Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .map_err(|_| LoadError::Upstream)?;
        let value = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            estimate(input)
        })
        .await
        .map_err(|_| LoadError::Upstream)?
        .map_err(|_| LoadError::History)?;
        *cache = Some(Snapshot {
            value: value.clone(),
            until: now_ms() + 60_000,
        });
        Ok(value)
    }

    async fn load(&self, pair: &Instrument) -> Result<Input, LoadError> {
        let binance = &self.markets.binance;
        let (points, mark, quote, capitalization, margin_profile, trades) = tokio::join!(
            self.recent_interest(&pair.id),
            binance.get::<Vec<Value>>(
                Endpoint::MarkKlines,
                json!({"symbol":pair.id,"interval":"5m","limit":578})
            ),
            binance.get::<Value>(Endpoint::PremiumIndex, json!({"symbol":pair.id})),
            self.capitalization(pair),
            self.margin_profile(&pair.id),
            binance.get::<Vec<Value>>(
                Endpoint::Klines,
                json!({"symbol":pair.id,"interval":"5m","limit":290})
            ),
        );
        let (points, mark, quote, trades) = (
            points?,
            mark.map_err(|_| LoadError::Upstream)?,
            quote.map_err(|_| LoadError::Upstream)?,
            trades.map_err(|_| LoadError::Upstream)?,
        );
        let margin_profile = margin_profile?;
        let now = now_ms();
        let as_of = quote["time"]
            .as_i64()
            .filter(|time| (now - 120_000..=now + 5_000).contains(time))
            .ok_or(LoadError::Upstream)?;
        let mark_price = positive(&quote["markPrice"])
            .filter(|_| quote["symbol"] == pair.id)
            .ok_or(LoadError::Upstream)?;
        let current = as_of.div_euclid(STEP) * STEP;
        let to = if points.iter().any(|point| point.time == current) {
            current
        } else {
            current - STEP
        };
        if !points.iter().any(|point| point.time == to) {
            return Err(LoadError::History);
        }
        let from = to - DAY;
        let before = points.first().ok_or(LoadError::History)?.time;
        let old = self.older_history(pair, from, before).await?;
        let mut bars = old.bars;
        let older_loaded = !bars.is_empty();
        bars.extend(
            mark_bars(&mark, &trades)
                .into_iter()
                .filter(|bar| !older_loaded || bar.time >= before),
        );
        let points = old
            .points
            .into_iter()
            .chain(points)
            .map(|point| (point.time, point))
            .collect::<HashMap<_, _>>();
        let interest = required_history(&points, &bars, from, to, pair.onboard_at, current)?;
        Ok(Input {
            symbol: pair.id.clone(),
            interest,
            bars,
            mark_price,
            as_of,
            capitalization,
            margin_profile: Some(margin_profile),
            calibration: Arc::clone(&self.calibration),
        })
    }

    async fn recent_interest(&self, symbol: &str) -> Result<Vec<Interest>, LoadError> {
        let entry = self.recent_interest.entry(symbol.to_owned()).await;
        let mut cache = entry.lock().await;
        if let Some(saved) = cache.as_ref().filter(|saved| saved.until > now_ms()) {
            return Ok(saved.value.clone());
        }
        let rows: Vec<Value> = self
            .markets
            .binance
            .get(
                Endpoint::OpenInterestHistory,
                json!({"symbol":symbol,"period":"5m","limit":289}),
            )
            .await
            .map_err(|_| LoadError::Upstream)?;
        let points = interests(&rows);
        *cache = Some(Snapshot {
            value: points.clone(),
            until: now_ms() + 15_000,
        });
        Ok(points)
    }

    async fn older_history(
        &self,
        pair: &Instrument,
        from: i64,
        before: i64,
    ) -> Result<Older, LoadError> {
        let entry = self.older.entry(pair.id.clone()).await;
        let mut cache = entry.lock().await;
        if let Some(saved) = cache.as_ref().filter(|saved| {
            saved.until > now_ms() && saved.value.from == from && saved.value.before == before
        }) {
            return Ok(saved.value.clone());
        }
        let listing = (pair.onboard_at + STEP - 1).div_euclid(STEP) * STEP;
        let start = listing.max(from);
        let (mut points, mut bars) = (Vec::new(), Vec::new());
        if start < before {
            let binance = &self.markets.binance;
            let mark_start = listing.max(start - DAY);
            let symbol = &pair.id;
            let (interest, mark, trades) = tokio::try_join!(
                history_pages(
                    binance,
                    symbol,
                    Endpoint::OpenInterestHistory,
                    start,
                    before,
                    500
                ),
                history_pages(
                    binance,
                    symbol,
                    Endpoint::MarkKlines,
                    mark_start,
                    before,
                    1_000
                ),
                history_pages(binance, symbol, Endpoint::Klines, start, before, 1_000),
            )?;
            points = interests(&interest);
            bars = mark_bars(&mark, &trades);
        }
        let value = Older {
            from,
            before,
            points,
            bars,
        };
        *cache = Some(Snapshot {
            value: value.clone(),
            until: now_ms() + STEP,
        });
        Ok(value)
    }

    async fn margin_profile(&self, symbol: &str) -> Result<MarginProfile, LoadError> {
        let now = now_ms();
        let mut profiles = self.profiles.lock().await;
        if let Some(profile) = profiles
            .profiles
            .get(symbol)
            .filter(|profile| profile.fetched_at.is_some_and(|at| now - at < 3_600_000))
        {
            return Ok(profile.clone());
        }
        if now >= profiles.next_attempt {
            let response = self
                .markets
                .http(
                    "https://www.binance.com",
                    "bapi/futures/v1/friendly/future/common/brackets",
                    &[],
                )
                .await;
            let now = now_ms();
            if let Ok(response) = response {
                if response["success"] == true {
                    profiles
                        .profiles
                        .retain(|_, profile| profile.fetched_at.is_some_and(|at| now - at < DAY));
                    profiles.profiles.extend(
                        response["data"]["brackets"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|row| {
                                Some((
                                    row["symbol"]
                                        .as_str()
                                        .filter(|symbol| !symbol.is_empty())?
                                        .to_owned(),
                                    read_margin(row, now)?,
                                ))
                            }),
                    );
                }
            }
            profiles.next_attempt = now + 60_000;
        }
        profiles
            .profiles
            .get(symbol)
            .filter(|profile| profile.fetched_at.is_some_and(|at| now_ms() - at < DAY))
            .cloned()
            .ok_or(LoadError::Margin)
    }

    async fn capitalization(&self, pair: &Instrument) -> Option<Value> {
        if pair.contract_type == "TRADIFI_PERPETUAL" {
            return None;
        }
        let entry = self.capital.entry(pair.id.clone()).await;
        let mut cache = entry.lock().await;
        let now = now_ms();
        if let Some(saved) = cache.as_ref().filter(|saved| saved.until > now) {
            return saved.value.clone();
        }
        let mut historical = self
            .research
            .daily_market_caps(pair, 361)
            .await
            .unwrap_or_default();
        if historical.is_empty() {
            let (a, b, c) = tokio::join!(
                self.research.daily_market_caps(pair, 181),
                self.research.daily_market_caps(pair, 61),
                self.research.daily_market_caps(pair, 31)
            );
            historical = a
                .unwrap_or_default()
                .into_iter()
                .chain(b.unwrap_or_default())
                .chain(c.unwrap_or_default())
                .collect();
        }
        let mut cap = median_cap(historical, "coingecko", now, pair.onboard_at);
        if cap
            .as_ref()
            .and_then(|cap| cap["windowDays"].as_i64())
            .unwrap_or(0)
            < 30
            && pair.base == pair.coin
            && bundled_coin(&pair.base).is_none()
            && bundle_candidate(&pair.base).is_none()
            && pair.base.bytes().take_while(u8::is_ascii_digit).count() < 3
        {
            let fallback: Vec<Value> = self
                .markets
                .binance
                .get(
                    Endpoint::OpenInterestHistory,
                    json!({"symbol":pair.id,"period":"1d","limit":30,"endTime":now}),
                )
                .await
                .unwrap_or_default();
            let rows = fallback
                .iter()
                .filter_map(|row| {
                    Some((
                        row["timestamp"].as_i64()?,
                        positive(&row["sumOpenInterestValue"])?
                            / positive(&row["sumOpenInterest"])?
                            * positive(&row["CMCCirculatingSupply"])?,
                    ))
                })
                .collect();
            if let Some(fallback) = median_cap(rows, "binance-cmc-proxy", now, pair.onboard_at)
                .filter(|fallback| {
                    fallback["samples"].as_u64().unwrap_or_default()
                        > cap
                            .as_ref()
                            .and_then(|cap| cap["samples"].as_u64())
                            .unwrap_or_default()
                })
            {
                cap = Some(fallback);
            }
        }
        let minutes = if cap.as_ref().is_some_and(|cap| cap["source"] == "coingecko") {
            360
        } else {
            15
        };
        *cache = Some(Snapshot {
            value: cap.clone(),
            until: now_ms() + minutes * 60_000,
        });
        cap
    }
}

pub(super) fn read_margin(row: &Value, now: i64) -> Option<MarginProfile> {
    let mut brackets: Vec<_> = row["riskBrackets"]
        .as_array()?
        .iter()
        .map(|data| {
            Some(MarginBracket {
                floor: number(&data["bracketNotionalFloor"])?,
                cap: number(&data["bracketNotionalCap"])?,
                rate: number(&data["bracketMaintenanceMarginRate"])?,
                deduction: number(&data["cumFastMaintenanceAmount"])?,
                max_leverage: number(&data["maxOpenPosLeverage"])?,
            })
        })
        .collect::<Option<_>>()?;
    brackets.sort_by(|a, b| a.floor.total_cmp(&b.floor));
    let first = brackets.first()?;
    let mut end = 0.0;
    for row in &brackets {
        if row.floor != end
            || row.cap <= row.floor
            || !(0.0..1.0).contains(&row.rate)
            || row.deduction < 0.0
            || row.max_leverage < 1.0
            || row.max_leverage.fract() != 0.0
        {
            return None;
        }
        end = row.cap;
    }
    if first.rate >= 1.0 / first.max_leverage {
        return None;
    }
    Some(MarginProfile {
        max_leverage: first.max_leverage,
        maintenance_rate: first.rate,
        notional_cap: first.cap,
        brackets,
        fetched_at: Some(now),
    })
}

pub(super) async fn history_pages(
    binance: &Binance,
    symbol: &str,
    endpoint: Endpoint,
    from: i64,
    to: i64,
    limit: i64,
) -> Result<Vec<Value>, LoadError> {
    let mut rows = Vec::new();
    for start in (from..to).step_by((limit * STEP) as usize) {
        let end = to.min(start + limit * STEP);
        let mut params =
            json!({"symbol":symbol,"startTime":start,"endTime":end-1,"limit":(end-start)/STEP});
        let interval = if matches!(endpoint, Endpoint::OpenInterestHistory) {
            "period"
        } else {
            "interval"
        };
        params[interval] = json!("5m");
        rows.extend(
            binance
                .get::<Vec<Value>>(endpoint, params)
                .await
                .map_err(|_| LoadError::Upstream)?,
        );
    }
    Ok(rows)
}

pub(super) fn interests(rows: &[Value]) -> Vec<Interest> {
    let mut output: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            Some(Interest {
                time: row["timestamp"].as_i64()?,
                quantity: number(&row["sumOpenInterest"]).filter(|value| *value >= 0.0)?,
            })
        })
        .collect();
    output.sort_by_key(|point| point.time);
    output
}

pub(super) fn mark_bars(mark: &[Value], trades: &[Value]) -> Vec<Bar> {
    let traded: HashMap<_, _> = trades
        .iter()
        .filter_map(|row| {
            let volume = number(&row[5]);
            let turnover_price = volume
                .filter(|volume| *volume > 0.0)
                .zip(number(&row[7]))
                .map(|(volume, turnover)| turnover / volume)
                .filter(|price| price.is_finite() && *price > 0.0);
            Some((row[0].as_i64()?, (volume, turnover_price)))
        })
        .collect();
    mark.iter()
        .filter_map(|row| {
            let time = row[0].as_i64()?;
            let (open, high, low, close) = (
                number(&row[1])?,
                number(&row[2])?,
                number(&row[3])?,
                number(&row[4])?,
            );
            let (volume, turnover_price) = traded.get(&time).copied().unwrap_or_default();
            if low <= 0.0 || !(low..=high).contains(&open) || !(low..=high).contains(&close) {
                return None;
            }
            Some(Bar {
                time,
                open: Some(open),
                high,
                low,
                close,
                volume,
                turnover_price,
            })
        })
        .collect()
}

pub(super) fn required_history(
    points: &HashMap<i64, Interest>,
    bars: &[Bar],
    from: i64,
    to: i64,
    onboard: i64,
    current: i64,
) -> Result<Vec<Interest>, LoadError> {
    let listing = (onboard + STEP - 1).div_euclid(STEP) * STEP;
    let mut start = from.max(listing);
    if listing > from {
        while start < to && !points.contains_key(&start) {
            start += STEP;
        }
    }
    if start >= to {
        return Err(LoadError::History);
    }
    let interest = (start..=to)
        .step_by(STEP as usize)
        .map(|time| points.get(&time).copied())
        .collect::<Option<Vec<_>>>()
        .ok_or(LoadError::History)?;
    let bars: HashMap<_, _> = bars.iter().map(|bar| (bar.time, bar)).collect();
    if (start..current).step_by(STEP as usize).any(|time| {
        bars.get(&time)
            .is_none_or(|bar| time < to && bar.volume.is_none_or(|volume| volume < 0.0))
    }) {
        return Err(LoadError::History);
    }
    Ok(interest)
}

pub(super) fn median_cap(rows: Vec<(i64, f64)>, source: &str, now: i64, onboard: i64) -> Option<Value> {
    let end = now.div_euclid(DAY) * DAY;
    let mut daily = BTreeMap::<i64, (i64, f64)>::new();
    for (time, cap) in rows
        .into_iter()
        .filter(|(time, cap)| (0..=end).contains(time) && cap.is_finite() && *cap > 0.0)
    {
        let day = time.div_euclid(DAY) * DAY;
        if daily.get(&day).is_none_or(|(prior, _)| time >= *prior) {
            daily.insert(day, (time, cap));
        }
    }
    let through = *daily.last_key_value()?.0;
    let summarize = |days, mut caps: Vec<f64>| {
        caps.sort_by(f64::total_cmp);
        let samples = caps.len();
        let median = (caps[(samples - 1) / 2] + caps[samples / 2]) / 2.0;
        json!({"medianUsd":median,"source":source,"windowDays":days,"samples":samples,"through":through})
    };
    if through >= end - DAY {
        let windows: &[i64] = if source == "binance-cmc-proxy" {
            &[30, 7]
        } else {
            &[360, 180, 60, 30]
        };
        for &days in windows {
            let caps: Vec<_> = daily
                .range(through - (days - 1) * DAY..)
                .map(|(_, (_, cap))| *cap)
                .collect();
            if caps.len() == days as usize {
                return Some(summarize(days, caps));
            }
        }
    }
    if onboard <= 0 || onboard > now || now - onboard >= 30 * DAY {
        return None;
    }
    let recent: Vec<_> = daily
        .iter()
        .filter(|(_, (time, _))| *time >= onboard)
        .collect();
    let first = *recent.first()?.0;
    Some(summarize(
        (through - first) / DAY + 1,
        recent.iter().map(|(_, (_, cap))| *cap).collect(),
    ))
}
