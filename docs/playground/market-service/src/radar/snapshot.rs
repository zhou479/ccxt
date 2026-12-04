//! 把雷达状态整理成页面要的数据：市场温度、异动最强、持仓量、资金费率与基差、强平、上下架和事件。

use super::*;

/// 一个合约在各窗口的异动：（合约, 24 小时成交额, 每个窗口的（涨跌幅, 强度））。
type MoveRow<'a> = (&'a String, f64, Vec<Option<(f64, Option<f64>)>>);

impl State {
    pub(super) fn snapshot(&self, now: i64, events: Vec<Value>, min_turnover: f64) -> Value {
        let mut eligible: Vec<(&String, f64)> = self
            .turnover
            .iter()
            .filter(|(symbol, _)| self.in_scope(symbol, min_turnover))
            .map(|(symbol, turnover)| (symbol, *turnover))
            .collect();
        eligible.sort_by(|left, right| left.0.cmp(right.0));
        let ready = eligible
            .iter()
            .filter(|(symbol, _)| self.series.get(*symbol).and_then(|series| series.window(60)).is_some_and(|(_, z)| z.is_some()))
            .count();

        // 异动强度：每个窗口里涨跌超过自身正常波动 3 倍的合约数。
        let mut moves = Vec::new();
        for (symbol, turnover) in &eligible {
            let Some(series) = self.series.get(*symbol) else { continue };
            let windows: Vec<_> = WINDOWS.iter().map(|minutes| series.window(*minutes)).collect();
            moves.push((*symbol, *turnover, windows));
        }
        let temperature: Vec<Value> = WINDOWS
            .iter()
            .enumerate()
            .map(|(index, minutes)| {
                let count = |up: bool| {
                    moves
                        .iter()
                        .filter(|(_, _, windows)| windows[index].and_then(|(_, z)| z).is_some_and(|z| if up { z >= Z_THRESHOLD } else { z <= -Z_THRESHOLD }))
                        .count()
                };
                json!({"minutes": minutes, "up": count(true), "down": count(false)})
            })
            .collect();
        let middle = WINDOWS.iter().position(|minutes| *minutes == 15).unwrap_or(0);
        let mut movers: Vec<_> = moves.iter().filter(|(_, _, windows)| windows[middle].and_then(|(_, z)| z).is_some()).collect();
        movers.sort_by(|left, right| {
            let z = |entry: &&MoveRow| entry.2[middle].and_then(|(_, z)| z).unwrap_or(0.0).abs();
            z(right).total_cmp(&z(left))
        });
        let movers: Vec<Value> = movers
            .iter()
            .take(TOP)
            .map(|(symbol, turnover, windows)| {
                let windows: Vec<Value> = WINDOWS
                    .iter()
                    .zip(windows)
                    .map(|(minutes, window)| {
                        json!({"minutes": minutes, "change": window.map(|(change, _)| round(change)), "z": window.and_then(|(_, z)| z).map(round)})
                    })
                    .collect();
                json!({"symbol": symbol, "turnover": turnover.round(), "windows": windows})
            })
            .collect();
        let btc = self.series.get("BTCUSDT").map(|series| {
            json!({"change5": series.window(5).map(|(change, _)| round(change)), "change60": series.window(60).map(|(change, _)| round(change))})
        });

        // 资金费率和基差。
        let interval = |symbol: &str| {
            self.intervals.as_ref().map(|intervals| intervals.get(symbol).copied().unwrap_or(DEFAULT_INTERVAL_HOURS))
        };
        let quote = |symbol: &String, turnover: f64, premium: &Premium| {
            json!({"symbol": symbol, "turnover": turnover.round(), "funding": premium.funding.map(|rate| round(rate * 100.0)),
                "basis": premium.basis().map(round), "intervalHours": interval(symbol)})
        };
        let mut funded: Vec<(&String, f64, &Premium, f64)> = eligible
            .iter()
            .filter_map(|(symbol, turnover)| {
                let premium = self.premium.get(*symbol)?;
                Some((*symbol, *turnover, premium, premium.funding?))
            })
            .collect();
        funded.sort_by(|left, right| right.3.total_cmp(&left.3));
        let highest: Vec<Value> = funded.iter().take(5).map(|(symbol, turnover, premium, _)| quote(symbol, *turnover, premium)).collect();
        let lowest: Vec<Value> = funded.iter().rev().take(5).map(|(symbol, turnover, premium, _)| quote(symbol, *turnover, premium)).collect();
        let weight: f64 = funded.iter().map(|(_, turnover, _, _)| turnover).sum();
        let average = (weight > 0.0).then(|| round(funded.iter().map(|(_, turnover, _, rate)| turnover * rate).sum::<f64>() / weight * 100.0));
        let mut basis: Vec<(&String, f64, &Premium, f64)> = eligible
            .iter()
            .filter_map(|(symbol, turnover)| {
                let premium = self.premium.get(*symbol)?;
                Some((*symbol, *turnover, premium, premium.basis()?))
            })
            .collect();
        basis.sort_by(|left, right| right.3.abs().total_cmp(&left.3.abs()));
        let basis: Vec<Value> = basis.iter().take(TOP).map(|(symbol, turnover, premium, _)| quote(symbol, *turnover, premium)).collect();
        let mut short: Vec<(&String, i64)> = self
            .intervals
            .iter()
            .flatten()
            .filter(|(symbol, hours)| **hours <= 2 && self.contracts.get(*symbol).is_some_and(|contract| contract.status == "TRADING"))
            .map(|(symbol, hours)| (symbol, *hours))
            .collect();
        short.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(right.0)));
        let short_intervals: Vec<Value> = short
            .iter()
            .map(|(symbol, hours)| {
                let premium = self.premium.get(*symbol);
                json!({"symbol": symbol, "intervalHours": hours, "turnover": self.turnover.get(*symbol).map(|turnover| turnover.round()),
                    "funding": premium.and_then(|premium| premium.funding).map(|rate| round(rate * 100.0)),
                    "basis": premium.and_then(Premium::basis).map(round)})
            })
            .collect();

        // 15 分钟强平。
        let mut forced: Vec<(&String, f64, f64)> = self
            .liquidations
            .iter()
            .filter(|(symbol, _)| self.in_scope(symbol, min_turnover))
            .map(|(symbol, entries)| {
                let recent = entries.iter().filter(|entry| entry.time >= now - LIQUIDATION_WINDOW);
                let (long, short) = recent.fold((0.0, 0.0), |(long, short), entry| {
                    if entry.long { (long + entry.value, short) } else { (long, short + entry.value) }
                });
                (symbol, long, short)
            })
            .filter(|(_, long, short)| long + short > 0.0)
            .collect();
        let long_total: f64 = forced.iter().map(|(_, long, _)| long).sum();
        let short_total: f64 = forced.iter().map(|(_, _, short)| short).sum();
        forced.sort_by(|left, right| (right.1 + right.2).total_cmp(&(left.1 + left.2)));
        let forced: Vec<Value> = forced
            .iter()
            .take(TOP)
            .map(|(symbol, long, short)| {
                let turnover = self.turnover.get(*symbol).copied().filter(|turnover| *turnover > 0.0);
                json!({"symbol": symbol, "long": long.round(), "short": short.round(), "turnover": turnover.map(f64::round),
                    // 强平金额通常远小于成交额，保留 4 位小数。
                    "share": turnover.map(|turnover| ((long + short) / turnover * 1e6).round() / 1e4)})
            })
            .collect();

        // 持仓量：按 15 分钟持仓量强度排序，以及四象限。
        let views: Vec<(&String, f64, OiView)> = eligible
            .iter()
            .filter_map(|(symbol, turnover)| Some((*symbol, *turnover, self.oi_view(symbol, now)?)))
            .collect();
        let mut strongest = views.clone();
        let strength = |view: &OiView| view.oi.z.unwrap_or(0.0).abs();
        strongest.sort_by(|left, right| strength(&right.2).total_cmp(&strength(&left.2)).then_with(|| right.2.oi.change.abs().total_cmp(&left.2.oi.change.abs())));
        let oi_rows: Vec<Value> = strongest.iter().take(TOP).map(|(symbol, turnover, view)| view.to_value(symbol, *turnover)).collect();
        let mut quadrants = serde_json::Map::new();
        for quadrant in [Quadrant::LongsOpening, Quadrant::ShortsCovering, Quadrant::ShortsOpening, Quadrant::LongsClosing] {
            let mut rows: Vec<_> = views.iter().filter(|(_, _, view)| Quadrant::of(view.price_change, view.oi.change) == quadrant).collect();
            rows.sort_by(|left, right| right.2.oi.change.abs().total_cmp(&left.2.oi.change.abs()));
            let rows: Vec<Value> = rows.iter().take(5).map(|(symbol, turnover, view)| view.to_value(symbol, *turnover)).collect();
            quadrants.insert(quadrant.key().to_owned(), Value::Array(rows));
        }
        let quiet = views.iter().filter(|(_, _, view)| view.quiet).count();

        // 下架排期和新上线合约。
        let mut delisting: Vec<(&String, &Contract)> = self.contracts.iter().filter(|(_, contract)| contract.delisting(now)).collect();
        delisting.sort_by_key(|(symbol, contract)| (contract.delivery, (*symbol).clone()));
        let delisting: Vec<Value> = delisting
            .iter()
            .map(|(symbol, contract)| json!({"symbol": symbol, "deliveryAt": contract.delivery, "status": contract.status}))
            .collect();
        let mut listed: Vec<(&String, &Contract)> = self
            .contracts
            .iter()
            .filter(|(_, contract)| contract.onboard > now - NEW_LISTING && !contract.delisting(now))
            .collect();
        listed.sort_by_key(|(symbol, contract)| (std::cmp::Reverse(contract.onboard), (*symbol).clone()));
        let listed: Vec<Value> = listed
            .iter()
            .map(|(symbol, contract)| {
                json!({"symbol": symbol, "onboardAt": contract.onboard, "status": contract.status,
                    "turnover": self.turnover.get(*symbol).map(|turnover| turnover.round())})
            })
            .collect();

        json!({
            "updatedAt": now,
            "minTurnover": min_turnover,
            "zThreshold": Z_THRESHOLD,
            "coverage": {"eligible": eligible.len(), "ready": ready, "openInterest": views.len()},
            "sources": {
                "tickers": self.tickers.to_value(),
                "premium": self.premium_source.to_value(),
                "fundingInfo": self.intervals_source.to_value(),
                "contracts": self.contracts_source.to_value(),
                "liquidations": self.liquidation_source.to_value(),
                "openInterest": self.oi_source.to_value(),
            },
            "temperature": temperature,
            "btc": btc,
            "movers": movers,
            "funding": {"highest": highest, "lowest": lowest, "average": average},
            "basis": basis,
            "shortIntervals": short_intervals,
            "liquidations": {"long": long_total.round(), "short": short_total.round(), "top": forced},
            "openInterest": {
                "rows": oi_rows,
                "quadrants": quadrants,
                "quiet": quiet,
                "rules": {"quietRange": QUIET_RANGE, "surgeChange": SURGE_CHANGE, "surgeZ": SURGE_Z},
            },
            "delisting": delisting,
            "listed": listed,
            "events": events,
        })
    }
}
