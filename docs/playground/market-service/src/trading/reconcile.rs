//! 对账：定期把本地进行中的交易和币安账户比对，并补全不完整的成交记录（只读，不下单）。

use super::*;

impl Trader {
    pub(super) async fn reconcile_if_due(&self) {
        {
            let mut last = self.last_reconcile.lock().await;
            if now_ms() - *last < RECONCILE_INTERVAL_MS {
                return;
            }
            *last = now_ms();
        }
        self.reconcile().await;
    }

    /// 对账：比对本地进行中的交易和币安的持仓、挂单、条件单；新出现的问题发钉钉提醒。
    /// 只读，不占交易台的锁（交易所请求本来就按客户端锁排队），免得每分钟让下单碰上「正忙」。
    /// 刚开仓的交易有 30 秒宽限，不会因为保护单还没挂上而误报。
    pub(super) async fn reconcile(&self) {
        let account = self.account.read().await;
        self.reconcile_locked(&account).await;
    }

    /// 对账本体。调用方不能拿着交易所客户端的锁。
    pub(super) async fn reconcile_locked(&self, account: &Account) {
        let Some(exchange) = &account.exchange else {
            *self.reconciliation.lock().await = Value::Null;
            return;
        };
        let trades: Vec<Trade> = self
            .store
            .active_trades()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter(|trade| trade.mode == account.settings.mode && account.matches_key(trade.account_fingerprint.as_deref()))
            .collect();
        let mut core = exchange.lock().await;
        let all = || [ExchangeValue::from_json(&json!({}))];
        let fetched = async {
            let positions = typed(core.fapi_private_v3_get_position_risk(&all())).await?.to_json();
            let orders = typed(core.fapi_private_get_open_orders(&all())).await?.to_json();
            let algos = typed(core.fapi_private_get_open_algo_orders(&all())).await?.to_json();
            Ok::<_, String>((positions, orders, algos))
        }
        .await;
        drop(core);
        let now = now_ms();
        let (issues, report) = match fetched {
            Ok((Value::Array(positions), Value::Array(orders), Value::Array(algos))) => {
                let issues = guard::reconcile(&trades, &positions, &orders, &algos, now);
                let report = guard::report(now, &issues, None);
                (issues, report)
            }
            Ok(_) => (Vec::new(), guard::report(now, &[], Some("无法解析币安返回的持仓或挂单。"))),
            Err(error) => (Vec::new(), guard::report(now, &[], Some(&format!("对账失败：{error}")))),
        };
        *self.reconciliation.lock().await = report;
        let mut notified = self.notified.lock().await;
        let current: HashSet<String> = issues.iter().map(guard::Issue::key).collect();
        let fresh: Vec<&guard::Issue> = issues.iter().filter(|issue| !notified.contains(&issue.key())).collect();
        if !fresh.is_empty() {
            let lines = fresh.iter().map(|issue| issue.message.clone()).collect();
            let id = format!("reconcile:{}", fresh.iter().map(|issue| issue.key()).collect::<Vec<_>>().join(","));
            self.notify("【交易保护】对账发现问题", lines, id);
        }
        // 已解决的问题从记录里去掉，再次出现时会重新提醒。
        *notified = current;
    }

    /// 盈亏事后核对：平仓 10 分钟后，按交易所成交记录重算一笔的已实现盈亏和手续费（每轮最多一笔）。
    /// 对不上就隔 5 分钟再试，最多 6 次，仍不行就把原因记下来，页面显示「核不出」。差得多会发钉钉。
    pub(super) async fn verify_pnl_if_due(&self) {
        const DELAY_MS: i64 = 10 * 60_000;
        const RETRY_MS: i64 = 5 * 60_000;
        const MAX_ATTEMPTS: u32 = 6;
        let Ok(_operation) = self.operations.try_lock() else { return; };
        let account = self.account.read().await;
        let Some(exchange) = &account.exchange else { return; };
        let now = now_ms();
        let recent_trades: Vec<Trade> = self
            .store
            .trades_opened_since(now - 3 * 86_400_000)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter(|trade| trade.mode == account.settings.mode && account.matches_key(trade.account_fingerprint.as_deref()))
            .collect();
        let mut attempts = self.verify_attempts.lock().await;
        let Some(mut trade) = recent_trades
            .iter()
            .filter(|trade| matches!(trade.status.as_str(), "closed" | "failed") && trade.entry_price.is_some()
                && trade.verification.is_none()
                && trade.closed_at.is_some_and(|closed| now - closed >= DELAY_MS)
                && attempts.get(&trade.id).is_none_or(|(_, last)| now - last >= RETRY_MS))
            .min_by_key(|trade| trade.closed_at)
            .cloned()
        else { return; };
        let Ok(mut core) = exchange.try_lock() else { return; };
        let closed = trade.closed_at.unwrap_or(now);
        let has_overlap = recent_trades.iter().any(|other| {
            other.id != trade.id
                && other.symbol == trade.symbol
                && other.entry_price.is_some()
                && other.opened_at <= closed + 5_000
                && other.closed_at.unwrap_or(now) >= trade.opened_at - 5_000
        });
        let request = [ExchangeValue::from_json(&json!({
            "symbol": trade.symbol, "startTime": trade.opened_at - 60_000, "endTime": (closed + DELAY_MS).min(now), "limit": 1000,
        }))];
        let fills = typed(core.fapi_private_get_user_trades(&request)).await.map(|value| value.to_json());
        // 只有持仓期跨过整点时才查资金费流水（省一次请求，也避免非整点短单受相邻交易干扰）。
        let incomes = if guard::crosses_funding_hour(trade.opened_at - 5_000, closed + 5_000) {
            let income_req = [ExchangeValue::from_json(&json!({
                "symbol": trade.symbol,
                "incomeType": "FUNDING_FEE",
                "startTime": trade.opened_at - 60_000,
                "endTime": (closed + 60_000).min(now),
                "limit": 1000,
            }))];
            Some(typed(core.fapi_private_get_income(&income_req)).await.map(|value| value.to_json()))
        } else {
            None
        };
        drop(core);
        let result = match (fills, incomes) {
            (Ok(Value::Array(fills)), None) => guard::verify_fills_with_funding(&trade, &fills, &[], has_overlap, now),
            (Ok(Value::Array(fills)), Some(Ok(Value::Array(incomes)))) => {
                guard::verify_fills_with_funding(&trade, &fills, &incomes, has_overlap, now)
            }
            (Ok(Value::Array(_)), Some(Ok(_))) => Err("资金费记录格式不对".into()),
            (Ok(Value::Array(_)), Some(Err(error))) => Err(format!("查资金费记录失败：{error}")),
            (Ok(_), _) => Err("成交记录格式不对".into()),
            (Err(error), _) => Err(format!("查成交记录失败：{error}")),
        };
        match result {
            Ok(verification) => {
                attempts.remove(&trade.id);
                let diff = verification["diff"].as_f64().unwrap_or(0.0);
                let funding = verification["funding"].as_f64().unwrap_or(0.0);
                trade.verification = Some(verification.clone());
                let _ = self.save(&trade);
                if diff.abs() >= 0.5 {
                    let mut lines = guard::trade_lines(&trade);
                    lines.push(format!(
                        "按成交与资金费核对：实际 {:+.2} USDT（估算 {:+.2}，差 {:+.2}，手续费 {:.2}，资金费 {:+.2}）",
                        verification["net"].as_f64().unwrap_or(0.0), verification["estimated"].as_f64().unwrap_or(0.0),
                        diff, verification["fees"].as_f64().unwrap_or(0.0), funding
                    ));
                    self.notify("【盈亏核对】实际和估算差得较多", lines, format!("verify:{}", trade.id));
                }
            }
            Err(reason) => {
                let entry = attempts.entry(trade.id.clone()).or_insert((0, now));
                entry.0 += 1;
                entry.1 = now;
                if entry.0 >= MAX_ATTEMPTS {
                    trade.verification = Some(json!({"at": now, "failed": reason}));
                    let _ = self.save(&trade);
                    attempts.remove(&trade.id);
                }
            }
        }
    }

    /// Read-only reconciliation of one incomplete trade per pass. Both the
    /// mode and account key must match the recorded trade.
    pub(super) async fn refresh_executions(&self) {
        let Ok(_operation) = self.operations.try_lock() else { return; };
        let account = self.account.read().await;
        let Some(exchange) = &account.exchange else { return; };
        let Ok(rows) = self.store.recent_trades(HISTORY_LIMIT) else { return; };
        let mut attempts = self.execution_attempts.lock().await;
        let now = now_ms();
        attempts.retain(|_, time| now - *time < 30 * EXECUTION_RETRY_MS);
        let Some(mut trade) = rows.into_iter()
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter(|trade| trade.mode == account.settings.mode
                && account.matches_key(trade.account_fingerprint.as_deref())
                && attempts.get(&trade.id).is_none_or(|last| now - *last >= EXECUTION_RETRY_MS)
                && trade.orders.iter().any(|order| trade.order_needs_execution(order)))
            .min_by_key(|trade| attempts.get(&trade.id).copied().unwrap_or_default())
        else { return; };
        let Ok(mut core) = exchange.try_lock() else { return; };
        attempts.insert(trade.id.clone(), now);
        drop(attempts);
        let deadline = tokio::time::Instant::now() + CHECK_INTERVAL;
        let mut changed = false;
        for index in 0..trade.orders.len() {
            let order = &trade.orders[index];
            if !trade.order_needs_execution(order) {
                continue;
            }
            let result = tokio::time::timeout_at(deadline, fetch_execution(&mut core, &trade, order)).await;
            let Ok(execution) = result else { break; };
            let Some(execution) = execution else { continue; };
            let order = &mut trade.orders[index];
            order.average = Some(execution.average());
            if order.kind == "entry" {
                trade.entry_price = order.average;
            } else if order.kind == "exit" {
                trade.exit_price = order.average;
            } else {
                order.status = "triggered".into();
                trade.exit_price = order.average;
                if trade.exit_reason.as_deref().is_some_and(|reason| reason.contains("来源")) {
                    trade.exit_reason = Some(if order.kind == "stop-loss" { "止损触发" } else { "止盈触发" }.into());
                }
            }
            order.execution = Some(execution);
            changed = true;
        }
        if changed {
            let _ = self.save(&trade);
        }
    }
}
