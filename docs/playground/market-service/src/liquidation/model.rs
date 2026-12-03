//! 强平价估算模型：按历史持仓量变化推算多空各杠杆的持仓分布，再换算成强平价格区间。

use super::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Weight {
    leverage: f64,
    long: f64,
    short: f64,
    maintenance_rate: f64,
    effective_margin_rate: f64,
}

pub(super) struct Position {
    entry: f64,
    leverage: f64,
    margin_rate: f64,
    margin_per_unit: f64,
    account_quantity: f64,
    price: f64,
    quantity: f64,
    opened_at: i64,
    has_added: bool,
}

pub(super) struct Weighting<'a> {
    profiles: [Vec<Weight>; 6],
    ranges: HashMap<i64, [usize; 5]>,
    cap_index: usize,
    cap_factor: f64,
    input: &'a Input,
}

impl<'a> Weighting<'a> {
    fn new(input: &'a Input, bars: &BTreeMap<i64, Bar>) -> Self {
        let cap_index = input
            .capitalization
            .as_ref()
            .and_then(|cap| cap["medianUsd"].as_f64())
            .and_then(|cap| CAP_LIMITS.iter().position(|limit| cap < *limit))
            .unwrap_or(if matches!(input.symbol.as_str(), "BTCUSDT" | "ETHUSDT") {
                6
            } else {
                3
            });
        let cap_factor = (input.calibration.market_cap_slope * (cap_index as f64 - 3.0)).exp();
        let profiles = std::array::from_fn(|level| {
            let factor = cap_factor * (input.calibration.volatility_slope * level as f64).exp();
            weights(factor, &input.calibration, input.margin_profile.as_ref())
        });
        Self {
            profiles,
            ranges: ranges(bars),
            cap_index,
            cap_factor,
            input,
        }
    }

    fn level(&self, time: i64) -> usize {
        self.ranges
            .get(&time)
            .and_then(|counts| counts.iter().rposition(|count| *count >= 5))
            .map_or(0, |index| index + 1)
    }

    fn details(&self, time: i64) -> Value {
        let level = self.level(time);
        let factor = (self.input.calibration.volatility_slope * level as f64).exp();
        let history = self.input.capitalization.is_some();
        json!({"capitalization":self.input.capitalization,"marketCapBand":{"belowUsd":CAP_LIMITS[self.cap_index],
            "label":if history {CAP_LABELS[self.cap_index]} else {"市值未知"},"factor":self.cap_factor,"index":self.cap_index,
            "source":if history {"history"} else {"fallback"}},"factor":self.cap_factor * factor,"volatilityFactor":factor,
            "weights":self.profiles[level],"marginProfile":self.input.margin_profile,"volatilityLevel":level+1,
            "volatilityCounts":self.ranges.get(&time),"thresholds":VOLATILITY_THRESHOLDS})
    }
}

pub(super) fn ranges(bars: &BTreeMap<i64, Bar>) -> HashMap<i64, [usize; 5]> {
    let mut recent = VecDeque::new();
    let mut counts = [0; 5];
    let mut result = HashMap::new();
    let mut previous = None;
    for bar in bars.values() {
        let Some(open) = bar.open.filter(|open| (bar.low..=bar.high).contains(open)) else {
            continue;
        };
        if bar.low <= 0.0 || bar.time % STEP != 0 {
            continue;
        }
        if previous != Some(bar.time - STEP) {
            recent.clear();
            counts.fill(0);
        }
        previous = Some(bar.time);
        let range = (bar.high - bar.low) / open;
        let band = VOLATILITY_THRESHOLDS
            .iter()
            .filter(|threshold| range - **threshold > f64::EPSILON)
            .count();
        if recent.len() == BARS_PER_DAY {
            let expired = recent.pop_front().unwrap_or_default();
            for count in counts.iter_mut().take(expired) {
                *count -= 1;
            }
        }
        recent.push_back(band);
        for count in counts.iter_mut().take(band) {
            *count += 1;
        }
        if recent.len() == BARS_PER_DAY {
            result.insert(bar.time + STEP, counts);
        }
    }
    result
}

pub(super) fn weights(factor: f64, calibration: &Calibration, profile: Option<&MarginProfile>) -> Vec<Weight> {
    let long_remaining = 1.0
        - calibration
            .leveraged
            .iter()
            .map(|weight| weight.long * factor)
            .sum::<f64>();
    let short_remaining = 1.0
        - calibration
            .leveraged
            .iter()
            .map(|weight| weight.short * factor)
            .sum::<f64>();
    let mut tiers: Vec<_> = (0..4)
        .map(|index| {
            (
                (index + 1) as f64,
                calibration.position.low_leverage_shares.long[index] * long_remaining,
                calibration.position.low_leverage_shares.short[index] * short_remaining,
            )
        })
        .collect();
    tiers.extend(
        calibration
            .leveraged
            .iter()
            .map(|tier| (tier.leverage, tier.long * factor, tier.short * factor)),
    );
    let exchange_ceiling = profile.map_or(20.0, |profile| profile.max_leverage);
    let ceiling = if exchange_ceiling < 50.0 {
        exchange_ceiling.min(20.0)
    } else {
        50.0
    };
    if tiers.iter().any(|(leverage, ..)| *leverage > ceiling) {
        let long = tiers
            .iter()
            .filter(|(leverage, ..)| *leverage >= ceiling)
            .map(|(_, long, _)| long)
            .sum();
        let short = tiers
            .iter()
            .filter(|(leverage, ..)| *leverage >= ceiling)
            .map(|(_, _, short)| short)
            .sum();
        tiers.retain(|(leverage, ..)| *leverage < ceiling);
        tiers.push((ceiling, long, short));
    }
    tiers
        .into_iter()
        .map(|(leverage, long, short)| {
            let multiplier = calibration.position.collateral_multipliers[if leverage <= 4.0 {
                0
            } else if leverage <= 10.0 {
                1
            } else {
                2
            }];
            let initial = 1.0 / leverage;
            let maintenance_rate = profile.map_or(0.0, |profile| profile.maintenance_rate);
            let effective_margin_rate = match profile {
                Some(profile) if multiplier != 1.0 && leverage != 1.0 => {
                    let notional = representative_notional(leverage, profile);
                    let bracket = profile
                        .brackets
                        .iter()
                        .find(|row| (row.floor..=row.cap).contains(&notional));
                    let maintenance = bracket.map_or(maintenance_rate, |row| {
                        (row.rate - row.deduction / notional).max(0.0)
                    });
                    (maintenance + multiplier * (initial - maintenance).max(0.0)).min(1.0)
                }
                _ => initial,
            };
            Weight {
                leverage,
                long,
                short,
                maintenance_rate,
                effective_margin_rate,
            }
        })
        .collect()
}

pub(super) fn representative_notional(leverage: f64, profile: &MarginProfile) -> f64 {
    let eligible = profile
        .brackets
        .iter()
        .rfind(|bracket| bracket.max_leverage >= leverage);
    (2.0 * profile.notional_cap)
        .min(eligible.map_or(profile.notional_cap, |bracket| bracket.cap) * 0.95)
}

pub(super) fn account_size(entry: f64, leverage: f64, profile: Option<&MarginProfile>) -> f64 {
    profile.map_or(1.0, |profile| {
        representative_notional(leverage, profile) / entry
    })
}

pub(super) fn liquidation_price(
    entry: f64,
    sign: f64,
    margin: f64,
    account: f64,
    profile: Option<&MarginProfile>,
) -> f64 {
    if let Some(profile) = profile {
        for row in &profile.brackets {
            let price =
                (entry + sign * (margin + row.deduction / account)) / (1.0 + sign * row.rate);
            if price <= 0.0 || (row.floor..=row.cap).contains(&(account * price)) {
                return price;
            }
        }
    }
    (entry + sign * margin) / (1.0 + sign * profile.map_or(0.0, |profile| profile.maintenance_rate))
}

pub(super) fn add_positions(
    positions: &mut [Position],
    mark: f64,
    sign: f64,
    net: f64,
    profile: Option<&MarginProfile>,
) -> f64 {
    let mut candidates = Vec::new();
    let mut eligible = 0.0;
    let mut tranche = HashMap::new();
    for (index, position) in positions.iter().enumerate() {
        if position.has_added
            || position.quantity <= 0.0
            || sign * (mark - position.entry) < (position.price - position.entry).abs() * NEAR
        {
            continue;
        }
        let price = tranche
            .entry(position.leverage.to_bits())
            .or_insert_with(|| {
                liquidation_price(
                    mark,
                    sign,
                    mark * position.margin_rate,
                    account_size(mark, position.leverage, profile),
                    profile,
                )
            });
        if sign * (*price - position.price) <= 0.0 {
            continue;
        }
        candidates.push(index);
        eligible += position.quantity;
    }
    if eligible == 0.0 {
        return net;
    }
    let allocated = (net * ADD_LIMIT).min(eligible * POSITION_ADD_LIMIT);
    for index in candidates {
        let position = &mut positions[index];
        let increment = allocated * (position.quantity / eligible);
        let total = position.quantity + increment;
        let tranche_margin = mark * position.margin_rate;
        position.entry = (position.entry * position.quantity + mark * increment) / total;
        position.margin_per_unit =
            (position.margin_per_unit * position.quantity + tranche_margin * increment) / total;
        position.account_quantity *= total / position.quantity;
        position.quantity += increment;
        position.price = liquidation_price(
            position.entry,
            sign,
            position.margin_per_unit,
            position.account_quantity,
            profile,
        );
        position.has_added = true;
    }
    net - allocated
}

pub(super) fn open_positions(
    positions: &mut Vec<Position>,
    side: usize,
    entry: f64,
    size: f64,
    time: i64,
    weights: &[Weight],
    profile: Option<&MarginProfile>,
) {
    if size <= 0.0 {
        return;
    }
    let sign = if side == LONG { -1.0 } else { 1.0 };
    for weight in weights {
        let share = if side == LONG {
            weight.long
        } else {
            weight.short
        };
        if share <= 0.0 {
            continue;
        }
        let account = account_size(entry, weight.leverage, profile);
        let margin = entry * weight.effective_margin_rate;
        positions.push(Position {
            entry,
            leverage: weight.leverage,
            margin_rate: weight.effective_margin_rate,
            margin_per_unit: margin,
            account_quantity: account,
            quantity: size * share,
            opened_at: time,
            has_added: false,
            price: liquidation_price(entry, sign, margin, account, profile),
        });
    }
}

pub(super) fn reduce(
    positions: &mut [Position],
    indices: &[usize],
    requested: f64,
    unknown: f64,
) -> (f64, f64) {
    if requested <= 0.0 {
        return (requested, unknown);
    }
    let stock = indices
        .iter()
        .fold(unknown, |sum, index| sum + positions[*index].quantity);
    let exited = requested.min(stock);
    if exited <= 0.0 {
        return (requested, unknown);
    }
    let retention = 1.0 - exited / stock;
    for index in indices {
        positions[*index].quantity *= retention;
    }
    (requested - exited, unknown * retention)
}

pub(super) fn ranked(
    positions: &mut [Position],
    mut group: Vec<(f64, usize)>,
    mark: f64,
    mut requested: f64,
) -> f64 {
    if requested <= 0.0 {
        return 0.0;
    }
    let distance = |index: usize| {
        if positions[index].price > 0.0 {
            (mark - positions[index].price).abs()
        } else {
            f64::INFINITY
        }
    };
    group.sort_by(|(first_rank, first), (second_rank, second)| {
        first_rank
            .total_cmp(second_rank)
            .then_with(|| distance(*second).total_cmp(&distance(*first)))
    });
    for (_, index) in group {
        let quantity = positions[index].quantity.min(requested);
        positions[index].quantity -= quantity;
        requested -= quantity;
        if requested <= 0.0 {
            return 0.0;
        }
    }
    requested
}

pub(super) fn exit_positions(
    positions: &mut [Position],
    sign: f64,
    mark: f64,
    interest: f64,
    net: f64,
    extra: f64,
    exit_price: f64,
) {
    let net_budget = net.min(interest);
    let extra_budget = extra.min(interest - net_budget);
    if net_budget <= 0.0 && extra_budget <= 0.0 {
        return;
    }
    let mut near = Vec::new();
    let mut available = Vec::new();
    let mut profitable = Vec::new();
    let mut tracked = 0.0;
    for (index, position) in positions.iter().enumerate() {
        tracked += position.quantity;
        let distance = sign * (mark - position.price);
        if sign * (mark - position.entry) < 0.0
            && position.price > 0.0
            && distance > 0.0
            && distance <= (position.entry - position.price).abs() * NEAR
        {
            near.push(index);
        } else {
            available.push(index);
            if net_budget > 0.0 && sign * (mark - position.entry) > 0.0 {
                profitable.push(index);
            }
        }
    }
    let mut unknown = (interest - tracked).max(0.0);
    if net_budget > 0.0 {
        let (remaining, _) = reduce(positions, &profitable, net_budget, 0.0);
        let (remaining, next_unknown) = reduce(positions, &available, remaining, unknown);
        unknown = next_unknown;
        if remaining > 0.0 {
            reduce(positions, &near, remaining, 0.0);
        }
    }
    if extra_budget <= 0.0 {
        return;
    }
    let old_stock = extra_budget * OLD_STOCK;
    let old_budget = (old_stock - unknown).max(0.0);
    unknown -= unknown.min(old_stock);
    let (mut oldest, mut preferred, mut high_profit) = (Vec::new(), Vec::new(), Vec::new());
    for index in available {
        let position = &positions[index];
        if position.quantity <= 0.0 {
            continue;
        }
        let gain = sign * (exit_price - position.entry) / position.entry;
        preferred.push((gain.abs(), index));
        if gain > 0.0 {
            high_profit.push((-gain, index));
        }
        if old_budget > 0.0 {
            oldest.push((position.opened_at as f64, index));
        }
    }
    let mut preferred_budget = extra_budget * PREFERRED_EXIT;
    preferred_budget += ranked(
        positions,
        high_profit,
        mark,
        extra_budget * HIGH_PROFIT_EXIT,
    );
    preferred_budget += reduce(positions, &near, extra_budget * NEAR_EXIT, 0.0).0;
    preferred_budget += ranked(positions, oldest, mark, old_budget);
    let remaining = ranked(positions, preferred, mark, preferred_budget) - unknown;
    if remaining > 0.0 {
        reduce(positions, &near, remaining, 0.0);
    }
}

pub(super) fn apply_change(
    positions: &mut [Vec<Position>; 2],
    previous: Interest,
    point: Interest,
    bar: Bar,
    weights: &[Weight],
    profile: Option<&MarginProfile>,
) {
    let mut liquidated = [0.0; 2];
    for (side, positions) in positions.iter_mut().enumerate() {
        positions.retain(|position| {
            if position.quantity <= 0.0 {
                return false;
            }
            let survives = if side == LONG {
                bar.low > position.price
            } else {
                bar.high < position.price
            };
            if !survives {
                liquidated[side] += position.quantity;
            }
            survives
        });
    }
    if point.quantity == 0.0 {
        positions.iter_mut().for_each(Vec::clear);
        return;
    }
    let change = point.quantity - previous.quantity;
    let excess = bar
        .volume
        .filter(|volume| *volume >= change.abs())
        .map_or(0.0, |volume| volume - change.abs());
    if change == 0.0 && excess == 0.0 {
        return;
    }
    let paired = excess * 0.50;
    let turnover = excess - paired;
    let open = bar.open.unwrap_or(bar.close);
    let long_share = if bar.close > open {
        DIRECTIONAL_TURNOVER
    } else if bar.close < open {
        1.0 - DIRECTIONAL_TURNOVER
    } else {
        0.5
    };
    let long_turnover = turnover * long_share;
    let pop = previous.quantity.min(point.quantity);
    let average = (previous.quantity + point.quantity) / 2.0;
    let net_increase = change.max(0.0);
    let net_decrease = (-change).max(0.0);
    let exit_rate = ((net_decrease + paired / 2.0) - net_decrease) / average;
    let after_paired = pop * (-exit_rate).exp();
    let paired_replacement = pop * -(-exit_rate).exp_m1();
    let price = bar.turnover_price.unwrap_or(bar.close);
    for (side, positions) in positions.iter_mut().enumerate() {
        let turnover = if side == LONG {
            long_turnover
        } else {
            turnover - long_turnover
        };
        let replacement = after_paired * -(-turnover / average).exp_m1();
        let forced = liquidated[side];
        let net_exits = (net_decrease - forced).max(0.0);
        let paired_exits = (paired_replacement - (forced - net_decrease).max(0.0)).max(0.0);
        let turnover_exits =
            (replacement - (forced - net_decrease - paired_replacement).max(0.0)).max(0.0);
        let extra = paired_exits + turnover_exits;
        let exit = if extra > 0.0 {
            bar.close + (price - bar.close) * (turnover_exits / extra)
        } else {
            bar.close
        };
        let sign = if side == LONG { 1.0 } else { -1.0 };
        exit_positions(
            positions,
            sign,
            bar.close,
            (previous.quantity - forced).max(0.0),
            net_exits,
            extra,
            exit,
        );
        let new = if net_increase > 0.0 {
            add_positions(positions, bar.close, -sign, net_increase, profile)
        } else {
            0.0
        };
        if price == bar.close {
            open_positions(
                positions,
                side,
                bar.close,
                new + paired_replacement + replacement,
                point.time,
                weights,
                profile,
            );
        } else {
            open_positions(
                positions,
                side,
                bar.close,
                new + paired_replacement,
                point.time,
                weights,
                profile,
            );
            open_positions(
                positions,
                side,
                price,
                replacement,
                point.time,
                weights,
                profile,
            );
        }
    }
}

pub(super) fn estimate(input: Input) -> Result<Value, &'static str> {
    if input.interest.len() > 1_000
        || input.bars.len() > 2_000
        || input.calibration.leveraged.len() > 20
        || input
            .margin_profile
            .as_ref()
            .is_some_and(|profile| profile.brackets.len() > 100)
        || input.mark_price <= 0.0
    {
        return Err("Invalid liquidation model inputs.");
    }
    let bars: BTreeMap<_, _> = input.bars.iter().map(|bar| (bar.time, *bar)).collect();
    let weighting = Weighting::new(&input, &bars);
    let points: Vec<_> = input
        .interest
        .iter()
        .filter(|point| point.time <= input.as_of)
        .copied()
        .collect();
    if points.len() < 2 || input.as_of.saturating_sub(points.last().unwrap().time) > STEP * 2 {
        return Err("Recent mark price and open interest data are incomplete.");
    }
    let first = points[0];
    let last = *points.last().unwrap();
    let mut positions = [Vec::new(), Vec::new()];
    for points in points.windows(2) {
        let (previous, next) = (points[0], points[1]);
        let bar = bars
            .get(&previous.time)
            .copied()
            .filter(|_| next.time.saturating_sub(previous.time) == STEP)
            .ok_or("A liquidation model input interval is missing.")?;
        apply_change(
            &mut positions,
            previous,
            next,
            bar,
            &weighting.profiles[weighting.level(next.time)],
            input.margin_profile.as_ref(),
        );
    }
    let (low, high) = input
        .bars
        .iter()
        .filter(|bar| (last.time..=input.as_of).contains(&bar.time))
        .fold((input.mark_price, input.mark_price), |(low, high), bar| {
            (low.min(bar.low), high.max(bar.high))
        });
    let (levels, covered, triggers) = bands(positions, input.mark_price, last.quantity, low, high);
    let now = input.as_of.div_euclid(STEP) * STEP;
    let scenarios: Vec<_> = weighting.profiles[weighting.level(now)]
        .iter()
        .map(|weight| weight.leverage)
        .collect();
    Ok(
        json!({"exchange":"binance","symbol":input.symbol,"model":"open-interest-weighted-leverage","calibrationId":input.calibration.id,
        "amountBasis":"modeled-notional","validationStatus":"reference-calibrated","asOf":input.as_of,"markPrice":input.mark_price,
        "interestFrom":first.time,"interestThrough":last.time,"lookbackMs":last.time-first.time,"intervalMs":STEP,
        "coverage":{"openInterestQuantity":last.quantity,"longQuantity":covered[LONG],"shortQuantity":covered[SHORT]},
        "bandWidthPercent":BAND_WIDTH*100.0,"leverageScenarios":scenarios,"leverageWeighting":weighting.details(now),
        "positionAddScenario":{"adverseDistanceFraction":NEAR,"maxNetIncreaseFraction":ADD_LIMIT,"maxPositionIncreaseFraction":POSITION_ADD_LIMIT},
        "positionExitScenario":{"directionalTurnoverShare":DIRECTIONAL_TURNOVER,"nearLiquidationDistanceFraction":NEAR,"preferredExitShare":PREFERRED_EXIT,
            "oldStockExitShare":OLD_STOCK,"highProfitExitShare":HIGH_PROFIT_EXIT,"nearLiquidationExitShare":NEAR_EXIT},
        "levels":levels,"triggers":{"long":triggers[LONG],"short":triggers[SHORT]}}),
    )
}

pub(super) fn bands(
    positions: [Vec<Position>; 2],
    mark: f64,
    interest: f64,
    low: f64,
    high: f64,
) -> (Vec<Value>, [f64; 2], [Vec<[f64; 2]>; 2]) {
    let width = mark * BAND_WIDTH;
    let mut buckets = HashMap::new();
    let mut covered = [0.0; 2];
    let mut triggers = [Vec::<[f64; 2]>::new(), Vec::new()];
    for (side, positions) in positions.into_iter().enumerate() {
        let mut indices: HashMap<u64, usize> = HashMap::new();
        for position in positions {
            let (price, quantity) = (position.price, position.quantity);
            if quantity <= 0.0
                || price <= 0.0
                || (if side == LONG {
                    price >= low
                } else {
                    price <= high
                })
            {
                continue;
            }
            covered[side] += quantity;
            if let Some(index) = indices.get(&price.to_bits()) {
                triggers[side][*index][1] += quantity;
            } else {
                indices.insert(price.to_bits(), triggers[side].len());
                triggers[side].push([price, quantity]);
            }
            let key = ((price - mark) / width).floor() as i32;
            let entry = buckets.entry(key).or_insert((0.0, 0.0));
            entry.0 += quantity;
            entry.1 += quantity * price;
        }
    }
    let max_notional = buckets
        .values()
        .map(|(_, amount)| *amount)
        .fold(0.0_f64, f64::max);
    let mut buckets: Vec<_> = buckets.into_iter().collect();
    buckets.sort_by_key(|(bucket, _)| ((2 * i64::from(*bucket) + 1).abs(), *bucket));
    let mut total = [0.0; 2];
    let mut levels: Vec<_> = buckets.into_iter().map(|(bucket,(quantity,notional))| {
        let price = notional / quantity;
        let side = if bucket < 0 {LONG} else {SHORT};
        let share = if interest > 0.0 {quantity / interest} else {0.0};
        let risk = if share >= 0.06 {"extreme"} else if share >= 0.03 {"high"} else if share >= 0.0025 {"elevated"} else {"low"};
        total[side] += notional;
        let distance = (price / mark - 1.0) * 100.0;
        let strength = notional / max_notional * 100.0;
        (strength, distance.abs(), json!({"side":if side == LONG {"long"} else {"short"},"price":price,"distancePercent":distance,
            "lowerPrice":(mark + f64::from(bucket) * width).max(0.0),"upperPrice":mark + (f64::from(bucket)+1.0) * width,
            "estimatedLiquidationUsdt":notional,"cumulativeEstimatedLiquidationUsdt":total[side],"strength":strength,"openInterestShare":share,"riskLevel":risk}))
    }).collect();
    levels.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.total_cmp(&b.1)));
    (
        levels.into_iter().map(|(_, _, value)| value).collect(),
        covered,
        triggers,
    )
}
