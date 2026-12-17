//! 下单执行：风控检查 → 限价 IOC 开仓（价格保护）→ 挂止损 / 止盈条件单并回读核对 → 到期或手动平仓。
//!
//! 几条安全规则（参考 arb-bot 的执行层）：
//! - **没有无上限的市价单**：开仓、平仓都是限价 IOC，买价不超过卖一 ×(1 + 滑点上限)，卖价不低于买一 ×(1 − 滑点上限)。
//!   限价内一点没成交就是「未成交」，不算失败；部分成交按实际数量挂止损止盈。
//! - **订单号先记下再发单**；超时、断线这类「结果未知」不当成失败、不重发，停在「待核对」按订单号回查。
//! - **下单后回读核对**订单类型、价格和方向（币安会悄悄忽略不认识的参数）；止损没确认挂上就立即平掉这笔。
//! - 平仓的数量每次都按交易所现在的持仓算，重试不会平多。

use super::*;

/// 「结果未知」的开仓单发出后，过了这么久交易所还查不到，才认定它没收到。
const NOT_FOUND_GRACE_MS: i64 = 15_000;
/// 平仓时限价内没平完，马上换新报价再试几次；还剩的交给后台每 5 秒重试。
const EXIT_ATTEMPTS: usize = 3;
/// 交易所持仓消失后，要隔这么久再确认一次，才认定已在交易所平掉。
const EXIT_CONFIRM_MS: i64 = 15_000;

/// 开仓单的结局。
pub(super) enum EntryResolution {
    Filled(Execution),
    Unfilled,
    /// 还不知道（查询失败、交易所还没查到）。
    Pending(String),
}

fn client_order_id(prefix: &str) -> String {
    let id = format!("{prefix}-{}", Uuid::new_v4().simple());
    id[..id.len().min(36)].to_owned()
}

impl Trader {
    /// Places a trade for a strategy: risk checks, protected limit entry, exchange-side
    /// stop-loss and take-profit. Returns the stored trade.
    pub async fn submit(&self, intent: OrderIntent, account_revision: Uuid, confirm: Option<&str>) -> TradeResult<Value> {
        let _operation = self.begin_operation().await?;
        let account = self.account.read().await;
        if account_revision != account.revision {
            return Err("币安账号设置已更新，请核对当前账号后重新确认下单。".into());
        }
        let settings = &account.settings;
        if settings.mode == Mode::Live && confirm.map(str::trim) != Some(intent.symbol.as_str()) {
            return Err(format!("实盘下单需要手输币种名 {} 确认。", intent.symbol));
        }
        let plan = self.prepare(&account, &intent, true).await?;
        let Some(exchange) = &account.exchange else {
            return Err("交易未开启。".into());
        };
        let shared_leverage = plan.shared_leverage;

        let mut core = exchange.lock().await;
        let cached = account.cached_setup(&intent.symbol).await;
        let (need_isolated, need_leverage) = setup_actions(
            cached,
            settings.isolated_margin,
            intent.leverage,
            shared_leverage,
            now_ms(),
        );
        if need_isolated {
            if let Err(error) = set_isolated_margin(&mut core, &intent.symbol).await {
                account.clear_setup(&intent.symbol).await;
                return Err(error);
            }
        }
        if need_leverage {
            if let Err(error) = set_entry_leverage(&mut core, &intent, shared_leverage).await {
                account.clear_setup(&intent.symbol).await;
                return Err(error);
            }
        }
        let isolated_now = if settings.isolated_margin {
            true
        } else {
            cached.is_some_and(|setup| setup.isolated)
        };
        account
            .remember_setup(
                &intent.symbol,
                SymbolSetup {
                    isolated: isolated_now,
                    leverage: intent.leverage,
                    verified_at: now_ms(),
                },
            )
            .await;

        // 报价变动时整体重算深度、结构位和风险预算，不能拿旧数量配新报价。
        let plan = if need_isolated || need_leverage || now_ms() - plan.quoted_at >= FRESH_PLAN_QUOTE_MS {
            let market = ensure_market(&mut core, &plan.unified).await?;
            Self::quote_plan(&mut core, settings, &intent, plan.unified, &market, shared_leverage).await?
        } else { plan };
        let Plan { unified, tick, amount, expected_price, quote, quoted_at, limit, stop, target, .. } = plan;
        let reference = if intent.side == Side::Long {quote.ask} else {quote.bid};
        let dynamic = intent.options.structure.is_some();

        // 预检和发单之间可能有一轮后台对账。此处持有交易所锁，最后核实一次，再作废旧快照。
        {
            let report = self.reconciliation.lock().await;
            if let Some(reason) = reconcile::entry_block(&report, now_ms()) {
                return Err(reason);
            }
        }
        self.invalidate_reconciliation().await;
        let now = now_ms();
        let mut trade = Trade {
            id: Uuid::new_v4().to_string(),
            strategy: StrategyRef {
                id: intent.strategy_id.clone(),
                name: intent.strategy_name.clone(),
            },
            mode: settings.mode,
            symbol: intent.symbol.clone(),
            unified_symbol: unified.clone(),
            side: intent.side,
            hedged: true,
            account_fingerprint: account.fingerprint.clone(),
            amount,
            notional: amount * reference,
            leverage: intent.leverage,
            entry_price: None,
            // 动态计划将绝对价格持久化。成交或重启后不能把告警距离平移到新价格。
            stop_loss: dynamic.then_some(expected_price * (1.0 - intent.side.sign() * stop / 100.0)),
            take_profit: dynamic.then_some(expected_price * (1.0 + intent.side.sign() * target / 100.0)),
            stop_loss_percent: stop,
            take_profit_percent: target,
            deadline: now + intent.max_hold_seconds as i64 * 1_000,
            status: "opening".into(),
            opened_at: now,
            closed_at: None,
            exit_price: None,
            exit_reason: None,
            error: None,
            note: intent.note.clone(),
            orders: Vec::new(),
            hidden: false,
            abnormal: None,
            report: None,
            excluded: false,
            verification: None,
            exit_seen_at: None,
            breakeven_1r: intent.options.breakeven_1r,
            breakeven_moved: false,
        };
        // 订单号先写进交易记录再发单：结果未知或服务中途重启时，都能按它查回这张单。
        let client_id = client_order_id("pg");
        let mut entry = failed_order("entry", intent.side.entry(), amount, None, "");
        entry.status = "sending".into();
        entry.error = None;
        entry.client_id = Some(client_id.clone());
        entry.price = Some(limit);
        trade.orders.push(entry);
        self.save(&trade)?;

        let sent = place_limit_ioc(
            &mut core,
            &unified,
            intent.side.entry(),
            amount,
            limit,
            json!({"newClientOrderId": &client_id, "positionSide": intent.side.position_side()}),
        )
        .await;
        let resolution = match sent {
            Ok(order) => self.entry_from_response(&mut core, &mut trade, &order, tick).await,
            Err(failure) if failure.unknown => {
                self.update_entry(&mut trade, |order| {
                    order.status = "unknown".into();
                    order.error = Some(failure.message.clone());
                });
                trade.status = "checking".into();
                trade.error = Some(format!("开仓结果未知（{}），正在按订单号核对，不会重发。", failure.message));
                self.save(&trade)?;
                tokio::time::sleep(Duration::from_secs(1)).await;
                self.resolve_entry(&mut core, &mut trade).await
            }
            Err(failure) => {
                // 被交易所明确拒单（如保证金或持仓模式外部被改）时清掉该合约的设置缓存，下次重试强制重新对齐。
                account.clear_setup(&intent.symbol).await;
                if failure.message.contains("-4061") {
                    *self.hedge_checked.lock().await = None;
                }
                self.update_entry(&mut trade, |order| {
                    order.status = "failed".into();
                    order.error = Some(failure.message.clone());
                });
                trade.status = "failed".into();
                trade.error = Some(format!("开仓被拒：{}", failure.message));
                trade.closed_at = Some(now_ms());
                self.save(&trade)?;
                let mut lines = guard::trade_lines(&trade);
                lines.push(format!("错误：{}", failure.message));
                self.notify("【开仓失败】", lines, format!("entry-failed:{}", trade.id));
                return Err(trade.error.clone().unwrap_or_default());
            }
        };
        let filled_at = now_ms();
        let result = self.settle_entry(&mut core, &mut trade, resolution, settings.max_slippage_percent).await;
        if let Some(fill) = trade.entry_price {
            trade.report = Some(guard::execution_report(intent.side, reference, limit, expected_price, fill, quoted_at, filled_at, now_ms()));
            let _ = self.save(&trade);
        }
        drop(core);
        self.invalidate_balance().await;
        result
    }

    /// 预览：走完和下单相同的全部检查，现拉盘口算出计划，不下单、不改任何设置。
    pub async fn preview(&self, intent: OrderIntent, account_revision: Uuid) -> TradeResult<Value> {
        let _operation = self.begin_operation().await?;
        let account = self.account.read().await;
        if account_revision != account.revision {
            return Err("币安账号设置已更新，请刷新后重试。".into());
        }
        let plan = self.prepare(&account, &intent, true).await?;
        Ok(plan.to_value(&intent, &account.settings))
    }

    /// 后台预检（「策略」页签的候选列表用）：和下单前同样的检查、同样给出计划，只读。
    /// 不占交易台的锁、不触发对账，所以用户的下单、平仓不会因为它返回「正忙」；
    /// 结果只作参考，真正下单时会在锁里重新检查一遍。
    pub async fn precheck(&self, intent: OrderIntent) -> TradeResult<Value> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SHUTTING_DOWN.into());
        }
        let account = self.account.read().await;
        let plan = self.prepare(&account, &intent, false).await?;
        Ok(plan.to_value(&intent, &account.settings))
    }

    /// 下单前的全部检查（每一条拒绝都写明是哪条规则拦的），通过后给出计划。只读，不改交易所设置。
    pub(super) async fn prepare(&self, account: &Account, intent: &OrderIntent, reconcile: bool) -> TradeResult<Plan> {
        let settings = &account.settings;
        let Some(exchange) = &account.exchange else {
            return Err(settings
                .problem
                .clone()
                .unwrap_or_else(|| "交易未开启，请在「账号设置」中连接币安。".into()));
        };
        Self::check_intent(settings, intent)?;
        if reconcile {
            self.ensure_fresh_reconciliation(account).await;
        }
        if let Some(reason) = self.entry_block(account).await {
            return Err(reason);
        }
        let cooldown = (settings.symbol_cooldown_minutes * 60_000.0) as i64;
        if cooldown > 0 {
            let recent = self.account_trades_since(account, now_ms() - cooldown);
            if let Some(rest) = guard::cooldown_remaining(&recent, &intent.symbol, now_ms(), cooldown) {
                return Err(format!(
                    "{} 上一笔交易刚平仓，冷却中，还要等约 {} 分钟（单币冷却在「设置」页的交易保护规则里改）。",
                    intent.symbol,
                    (rest + 59_999) / 60_000
                ));
            }
        }
        let active = self.store.active_trades().map_err(|_| "无法读取进行中的交易。")?;
        let account_trades: Vec<&Value> = active.iter().filter(|trade| trade["mode"] == json!(settings.mode)
            && account.matches_key(trade["accountFingerprint"].as_str())).collect();
        if account_trades.len() >= settings.max_open_trades {
            return Err(format!(
                "进行中的交易已达上限 {} 笔（在「设置」页的交易保护规则里改）。",
                settings.max_open_trades
            ));
        }
        if account_trades.iter().any(|trade| blocks_entry(trade, intent)) {
            return Err(format!("{} 已有同方向或旧单向持仓的策略交易。", intent.symbol));
        }
        let contract = self
            .market_data
            .contract(&intent.symbol)
            .await
            .map_err(|_| "无法读取币安合约列表，请稍后重试。")?
            .ok_or_else(|| format!("{} 不是可交易的币安 USDT 永续合约。", intent.symbol))?;
        let unified = format!("{}/{}:{}", contract.base, contract.quote, contract.quote);

        let mut core = exchange.lock().await;
        let market = ensure_market(&mut core, &unified).await?;
        // 后台预检 5 分钟内确认过双向持仓就不再查；用户刚点完预览马上点下单（60 秒内）也复用，省一次权重 30 的往返。
        let hedge_ttl = if reconcile { SUBMIT_HEDGE_CACHE_MS } else { HEDGE_CHECK_MS };
        let hedge_fresh = self.hedge_checked.lock().await
            .is_some_and(|(revision, at)| revision == account.revision && now_ms() - at < hedge_ttl);
        if !hedge_fresh {
            require_hedge_mode(&mut core).await?;
            *self.hedge_checked.lock().await = Some((account.revision, now_ms()));
        }
        // 后台预检顺手只读预热合约当前的逐仓与杠杆配置，真正点下单时若已匹配即可零往返直发订单。
        if !reconcile {
            let setup_fresh = account
                .cached_setup(&intent.symbol)
                .await
                .is_some_and(|setup| now_ms() - setup.verified_at < SYMBOL_SETUP_TTL_MS);
            if !setup_fresh {
                if let Some(setup) = fetch_symbol_setup(&mut core, &intent.symbol).await {
                    account.remember_setup(&intent.symbol, setup).await;
                }
            }
        }
        let positions = position_rows(&mut core, &intent.symbol).await?;
        if position_value(&positions, &intent.symbol, intent.side.position_side(), "positionAmt").abs() > 0.0 {
            return Err(format!("{} 在交易所已有同方向持仓，本次不下单。", intent.symbol));
        }
        let opposite = intent.side.opposite().position_side();
        let opposite_orders = check_open_orders(&mut core, &intent.symbol, intent.side).await?;
        let shared_leverage = account_trades.iter().any(|trade| trade["symbol"] == intent.symbol.as_str())
            || position_value(&positions, &intent.symbol, opposite, "positionAmt").abs() > 0.0
            || opposite_orders;

        Self::quote_plan(&mut core, settings, intent, unified, &market, shared_leverage).await
    }

    async fn quote_plan(core: &mut BinanceusdmCore, settings: &Settings, intent: &OrderIntent, unified: String,
        market: &Value, shared_leverage: bool) -> TradeResult<Plan> {
        let tick = price_tick(market).ok_or_else(|| format!("无法读取 {unified} 的价格精度。"))?;
        let funds = available_usdt(core).await;
        let quote = book_quote(core, &intent.symbol).await?;
        let quoted_at = now_ms();
        let buy = intent.side == Side::Long;
        let reference = if buy { quote.ask } else { quote.bid };
        let limit = protected_price(buy, quote, settings.max_slippage_percent, tick);
        let book = order_book(core, &intent.symbol).await?;
        let levels = if buy { &book.asks } else { &book.bids };
        let mut depth_fitted = None;
        let mut budget = if intent.options.risk_usdt > 0.0 {
            // 先按最优价估算预算，再按真实深度收缩，避免用金额上限去试吃整本盘口。
            price_terms(intent, reference, reference)?.3.min(settings.max_notional)
        } else { intent.notional };
        // 每次缩量都必须按新的吃单均价复算，数量向下取交易所步长。
        for _ in 0..6 {
            let amount = order_amount(core, &unified, market, budget, reference)?;
            let expected_price = match fill_estimate(levels, amount, limit, buy) {
                Ok(price) => price,
                Err(available) if intent.options.depth_fit && available > 0.0 => {
                    depth_fitted = Some(budget);
                    budget = available * 0.95 * reference;
                    continue;
                }
                Err(available) => return Err(format!("盘口太薄，保护价内可成交 {available}，需要 {amount}。")),
            };
            let (stop, target, cost, cap) = price_terms(intent, reference, expected_price)?;
            let cap = cap.min(settings.max_notional);
            let notional = amount * expected_price;
            if (intent.options.risk_usdt > 0.0 || intent.strategy_id == crate::desk::ID) && notional > cap * (1.0 + 1e-10) {
                budget = cap * reference / expected_price;
                continue;
            }
            let net = net_risk_reward(stop,target,cost);
            if intent.options.min_net_rr > 0.0 && net < intent.options.min_net_rr {
                let min = intent.options.min_net_rr;
                let needed = min * (stop + cost) + cost;
                return Err(format!("双边成本约 {cost:.3}%，净盈亏比 {net:.2} 低于 {min}。按当前止损，毛止盈至少需 {needed:.2}%。"));
            }
            let margin = notional / f64::from(intent.leverage);
            let available = check_margin(funds, margin)?;
            return Ok(Plan { unified, tick, shared_leverage, quote, quoted_at, amount, limit, expected_price, notional,
                margin, available, depth_fitted, stop, target });
        }
        Err("盘口估算未能满足金额或风险预算，请刷新再试。".into())
    }

    /// 对账结果太旧或上次失败时，开仓前现对一次。
    async fn ensure_fresh_reconciliation(&self, account: &Account) {
        let report = self.reconciliation.lock().await.clone();
        if reconcile::needs_refresh(&report, now_ms()) {
            self.reconcile_locked(account).await;
            *self.last_reconcile.lock().await = now_ms();
        }
    }

    /// 改交易记录里那张开仓单。
    fn update_entry(&self, trade: &mut Trade, change: impl FnOnce(&mut TradeOrder)) {
        if let Some(order) = trade.orders.iter_mut().rev().find(|order| order.kind == "entry") {
            change(order);
        }
    }

    /// 开仓单的直接回应：回读核对，再看成交了多少；看不出结局时按订单号回查。
    async fn entry_from_response(&self, core: &mut BinanceusdmCore, trade: &mut Trade, order: &Value, tick: f64) -> EntryResolution {
        let info = &order["info"];
        let limit = trade.orders.iter().rev().find(|order| order.kind == "entry").and_then(|order| order.price).unwrap_or(0.0);
        let mismatch = limit_order_mismatch(info, trade.side.entry(), Some(trade.side.position_side()), limit, tick);
        self.update_entry(trade, |entry| {
            entry.exchange_id = order_id(&order["id"]).or_else(|| order_id(&info["orderId"]));
            entry.status = "placed".into();
        });
        if let Some(problem) = &mismatch {
            trade.error = Some(format!("开仓单回读不符：{problem}"));
        }
        match final_execution(info) {
            // 回读不符时也照实际成交处理：已经成交的仓位必须挂上保护。
            Some(execution) => self.record_entry_execution(trade, execution),
            None => self.resolve_entry(core, trade).await,
        }
    }

    fn record_entry_execution(&self, trade: &mut Trade, execution: Option<Execution>) -> EntryResolution {
        self.update_entry(trade, |order| {
            order.status = if execution.is_some() { "filled" } else { "expired" }.into();
            order.average = execution.as_ref().map(Execution::average);
            order.execution = execution.clone();
            order.error = None;
        });
        match execution {
            Some(execution) => EntryResolution::Filled(execution),
            None => EntryResolution::Unfilled,
        }
    }

    /// 按订单号查开仓单的结局。还挂着就撤掉（IOC 不该挂着），等下一次再看最终结果。
    pub(super) async fn resolve_entry(&self, core: &mut BinanceusdmCore, trade: &mut Trade) -> EntryResolution {
        let Some(entry) = trade.orders.iter().rev().find(|order| order.kind == "entry").cloned() else {
            return EntryResolution::Pending("交易记录里没有开仓单。".into());
        };
        let Some(client_id) = entry.client_id.clone() else {
            return EntryResolution::Pending("开仓单没有订单号，无法核对。".into());
        };
        match order_by_client_id(core, &trade.symbol, &client_id).await {
            Ok(Some(order)) => {
                self.update_entry(trade, |entry| entry.exchange_id = order_id(&order["orderId"]).or(entry.exchange_id.clone()));
                match final_execution(&order) {
                    Some(execution) => self.record_entry_execution(trade, execution),
                    None => {
                        cancel_by_client_id(core, &trade.symbol, &client_id).await;
                        EntryResolution::Pending("开仓单还挂在盘口上，已撤单，等待最终结果。".into())
                    }
                }
            }
            Ok(None) if now_ms() - entry.time >= NOT_FOUND_GRACE_MS => {
                self.update_entry(trade, |order| {
                    order.status = "expired".into();
                    order.error = Some("交易所查无此单，认定没有收到。".into());
                });
                EntryResolution::Unfilled
            }
            Ok(None) => EntryResolution::Pending("交易所暂时还查不到这张单。".into()),
            Err(failure) => EntryResolution::Pending(format!("查询订单失败：{}", failure.message)),
        }
    }

    /// 按开仓单的结局收尾：成交了就挂保护单；没成交记「未成交」；不知道就停在「待核对」。
    pub(super) async fn settle_entry(
        &self,
        core: &mut BinanceusdmCore,
        trade: &mut Trade,
        resolution: EntryResolution,
        slippage: f64,
    ) -> TradeResult<Value> {
        // 兜底：认定「没成交」之前再看一眼交易所的持仓。下单前已确认这个方向没有持仓，
        // 现在有就是这张单成交了（宁可多挂一次保护，也不能留下没有止损的仓位）。
        let resolution = match resolution {
            EntryResolution::Unfilled => match position_execution(core, trade).await {
                Ok(Some(execution)) => {
                    self.update_entry(trade, |order| {
                        order.status = "filled".into();
                        order.average = Some(execution.average());
                        order.execution = Some(execution.clone());
                        order.error = Some("订单回应看不出成交，按交易所持仓认定已成交。".into());
                    });
                    EntryResolution::Filled(execution)
                }
                Ok(None) => EntryResolution::Unfilled,
                Err(error) => EntryResolution::Pending(format!("无法核对持仓：{error}")),
            },
            other => other,
        };
        match resolution {
            EntryResolution::Filled(execution) => self.protect(core, trade, execution, slippage).await,
            EntryResolution::Unfilled => {
                self.invalidate_reconciliation().await;
                trade.status = "unfilled".into();
                trade.closed_at = Some(now_ms());
                trade.error = None;
                trade.exit_reason = Some(format!(
                    "限价内没有成交（价格保护 {}%），没有开仓。",
                    guard::trim_number(slippage)
                ));
                self.save(trade)?;
                Ok(trade.public_value())
            }
            EntryResolution::Pending(reason) => {
                let first = trade.abnormal.is_none();
                trade.status = "checking".into();
                trade.error = Some(format!("开仓结果未知：{reason} 后台会按订单号继续核对，不会重发。"));
                self.save(trade)?;
                if first {
                    self.note_abnormal(trade, "开仓结果未知").await;
                    let mut lines = guard::trade_lines(trade);
                    lines.push(reason.clone());
                    self.notify("【开仓待核对】", lines, format!("entry-checking:{}", trade.id));
                }
                Err(format!("开仓结果未知：{reason} 这笔停在「待核对」，后台会按订单号继续核对，请不要重复下单。"))
            }
        }
    }

    /// 开仓成交后：记下成交价和数量，在交易所挂止损和止盈并回读核对。止损没挂上就立即平掉。
    async fn protect(&self, core: &mut BinanceusdmCore, trade: &mut Trade, execution: Execution, slippage: f64) -> TradeResult<Value> {
        let amount = execution.filled;
        let entry_price = execution.average();
        trade.entry_price = Some(entry_price);
        trade.amount = amount;
        trade.notional = execution.quote;
        let sign = trade.side.sign();
        let stop_loss = trade.stop_loss.unwrap_or(entry_price * (1.0 - sign * trade.stop_loss_percent / 100.0));
        let take_profit = trade.take_profit.unwrap_or(entry_price * (1.0 + sign * trade.take_profit_percent / 100.0));
        trade.stop_loss_percent = (1.0 - stop_loss / entry_price) * sign * 100.0;
        trade.take_profit_percent = (take_profit / entry_price - 1.0) * sign * 100.0;
        trade.stop_loss = Some(stop_loss);
        trade.take_profit = Some(take_profit);
        self.invalidate_reconciliation().await;
        trade.status = "open".into();
        self.save(trade)?;

        // Protect the position on the exchange so it survives a crash of this service.
        let mut stop_error = None;
        let mut warnings = Vec::new();
        for (kind, key, price) in [
            ("stop-loss", "stopLossPrice", stop_loss),
            ("take-profit", "takeProfitPrice", take_profit),
        ] {
            let params = json!({key: price, "positionSide": trade.side.position_side(), "workingType": "MARK_PRICE"});
            let problem = match place_trigger(core, &trade.unified_symbol, trade.side.exit(), amount, params).await {
                Ok(order) => {
                    trade.orders.push(order_record(kind, trade.side.exit(), amount, Some(price), &order, "placed"));
                    match trigger_order_mismatch(&order["info"], kind, trade.side.exit(), trade.side.position_side(), price) {
                        Some(problem) => {
                            // 挂上的不是我们要的单子：撤掉，当成没挂上。
                            cancel_trigger(core, trade, kind).await;
                            Some(format!("{kind} 条件单回读不符：{problem}"))
                        }
                        None => None,
                    }
                }
                Err(failure) => {
                    let mut order = failed_order(kind, trade.side.exit(), amount, Some(price), &failure.message);
                    if failure.unknown {
                        order.status = "unknown".into();
                    }
                    trade.orders.push(order);
                    Some(format!("{kind} 条件单下单{}：{}", if failure.unknown { "结果未知" } else { "失败" }, failure.message))
                }
            };
            if let Some(problem) = problem {
                if kind == "stop-loss" {
                    stop_error = Some(problem);
                    break;
                }
                warnings.push(problem);
            }
        }
        self.save(trade)?;
        if let Some(error) = stop_error {
            // Never leave an unprotected position behind.
            self.note_abnormal(trade, "止损单没挂上，被迫平仓").await;
            self.close_locked(core, trade, "止损单没挂上，已平仓", slippage).await;
            if trade.status == "closed" {
                trade.status = "failed".into();
            }
            trade.error = Some(trade.error.as_ref().map_or_else(|| error.clone(), |close| format!("{error}；{close}")));
            self.save(trade)?;
            return Err(error);
        }
        if !warnings.is_empty() {
            trade.error = Some(warnings.join("；"));
            self.save(trade)?;
        }
        let title = if warnings.is_empty() { "【开仓】" } else { "【开仓】止盈单没挂上，止损在" };
        self.notify(title, guard::trade_lines(trade), format!("open:{}", trade.id));
        Ok(trade.public_value())
    }

    pub(super) fn check_intent(settings: &Settings, intent: &OrderIntent) -> TradeResult<()> {
        if !intent.notional.is_finite() || intent.notional <= 0.0 {
            return Err("下单金额必须大于 0。".into());
        }
        if intent.notional > settings.max_notional && intent.options.risk_usdt <= 0.0 {
            return Err(format!(
                "下单金额 {} USDT 超过单笔上限 {} USDT（在「设置」页的交易保护规则里改）。",
                intent.notional, settings.max_notional
            ));
        }
        if intent.leverage < 1 || intent.leverage > settings.max_leverage {
            return Err(format!("杠杆必须在 1 到 {} 倍之间。", settings.max_leverage));
        }
        if intent.options.structure.is_none() && !(0.1..=20.0).contains(&intent.stop_loss_percent) {
            return Err("止损幅度必须在 0.1% 到 20% 之间。".into());
        }
        // The stop must trigger before liquidation; keep a margin below 1/leverage.
        if intent.options.structure.is_none() && intent.stop_loss_percent >= 80.0 / intent.leverage as f64 {
            return Err(format!(
                "{} 倍杠杆下止损幅度必须小于 {:.2}%，否则可能先被强平。",
                intent.leverage,
                80.0 / intent.leverage as f64
            ));
        }
        if !(0.1..=50.0).contains(&intent.take_profit_percent) {
            return Err("止盈幅度必须在 0.1% 到 50% 之间。".into());
        }
        if !(60..=86_400).contains(&intent.max_hold_seconds) {
            return Err("最长持仓时间必须在 1 分钟到 24 小时之间。".into());
        }
        if !crate::routes::valid_symbol(&intent.symbol) {
            return Err("交易对格式无效。".into());
        }
        Ok(())
    }

    /// 平仓预览：现拉盘口，算出这笔现在能平多少、预估成交价和预估盈亏，不下单。
    pub async fn close_preview(&self, id: &str) -> TradeResult<Value> {
        let _operation = self.begin_operation().await?;
        let account = self.account.read().await;
        let Some(exchange) = &account.exchange else {
            return Err("交易未开启。".into());
        };
        let trade = self.load(id)?;
        if trade.mode != account.settings.mode || !account.matches_key(trade.account_fingerprint.as_deref()) {
            return Err("请用这笔交易原来的账户处理平仓。".into());
        }
        if !trade.is_active() {
            return Err("这笔交易已经结束。".into());
        }
        let mut core = exchange.lock().await;
        let mut plan = self.close_plan(&mut core, &trade, account.settings.max_slippage_percent).await?;
        plan["confirmRequired"] = json!(account.settings.mode == Mode::Live);
        plan["confirmText"] = json!(trade.symbol);
        Ok(plan)
    }

    /// 一键全平预览：当前账户每笔进行中的交易现在平掉的预估。
    pub async fn close_all_preview(&self) -> TradeResult<Value> {
        let _operation = self.begin_operation().await?;
        let account = self.account.read().await;
        let Some(exchange) = &account.exchange else {
            return Ok(json!({"trades": [], "total": 0.0, "confirmRequired": false}));
        };
        let active = self.store.active_trades().map_err(|_| "无法读取进行中的交易。")?;
        let mut rows = Vec::new();
        let mut total = 0.0;
        let mut core = exchange.lock().await;
        for row in active {
            let Ok(trade) = serde_json::from_value::<Trade>(row) else { continue };
            if trade.mode != account.settings.mode || !account.matches_key(trade.account_fingerprint.as_deref()) {
                continue;
            }
            match self.close_plan(&mut core, &trade, account.settings.max_slippage_percent).await {
                Ok(plan) => {
                    total += plan["expectedPnl"].as_f64().unwrap_or(0.0);
                    rows.push(plan);
                }
                Err(error) => rows.push(json!({"tradeId": trade.id, "symbol": trade.symbol, "side": trade.side, "error": error})),
            }
        }
        Ok(json!({
            "trades": rows,
            "total": (total * 100.0).round() / 100.0,
            "confirmRequired": account.settings.mode == Mode::Live,
            "confirmText": guard::CLOSE_ALL_CONFIRMATION,
        }))
    }

    /// 一笔交易现在平掉的预估：交易所的剩余持仓、带价格保护的限价、按盘口吃完的预估成交价和预估盈亏。
    async fn close_plan(&self, core: &mut BinanceusdmCore, trade: &Trade, slippage: f64) -> TradeResult<Value> {
        let market = ensure_market(core, &trade.unified_symbol).await?;
        let tick = price_tick(&market).ok_or("无法读取价格精度。")?;
        let remaining = trade_position(core, trade).await?.abs();
        let quote = book_quote(core, &trade.symbol).await?;
        let (side, amount, _) = closing_order(trade, if trade.side == Side::Long { remaining } else { -remaining });
        let buy = side == "buy";
        let limit = protected_price(buy, quote, slippage, tick);
        let book = order_book(core, &trade.symbol).await?;
        let levels = if buy { &book.asks } else { &book.bids };
        let (expected, fillable) = match fill_estimate(levels, amount, limit, buy) {
            Ok(price) => (Some(price), amount),
            Err(available) => (None, available),
        };
        let best = if buy { quote.ask } else { quote.bid };
        let estimate_price = expected.unwrap_or(best);
        Ok(json!({
            "tradeId": trade.id,
            "symbol": trade.symbol,
            "side": trade.side,
            "amount": amount,
            "entryPrice": trade.entry_price,
            "bestPrice": best,
            "limitPrice": limit,
            "expectedPrice": expected,
            "fillable": fillable,
            "expectedPnl": guard::close_estimate(trade, estimate_price, amount).map(|pnl| (pnl * 100.0).round() / 100.0),
            "note": if remaining == 0.0 { Some("交易所里已经没有这笔持仓，确认后只会撤掉止损止盈并结束记录。".to_owned()) }
                else if expected.is_none() { Some(format!("价格保护 {}% 以内只能平 {}，剩下的后台会按新报价继续平。", guard::trim_number(slippage), guard::trim_number(fillable))) }
                else { None },
        }))
    }

    /// Manually closes one open trade with a protected limit order. 实盘要手输币种名确认。
    pub async fn close(&self, id: &str, confirm: Option<&str>) -> TradeResult<Value> {
        let _operation = self.begin_operation().await?;
        let account = self.account.read().await;
        let Some(exchange) = &account.exchange else {
            return Err("交易未开启。".into());
        };
        let mut trade = self.load(id)?;
        if trade.mode != account.settings.mode || !account.matches_key(trade.account_fingerprint.as_deref()) {
            return Err("请用这笔交易原来的账户处理平仓。".into());
        }
        if !trade.is_active() {
            return Err("这笔交易已经结束。".into());
        }
        if account.settings.mode == Mode::Live && confirm.map(str::trim) != Some(trade.symbol.as_str()) {
            return Err(format!("实盘平仓需要手输币种名 {} 确认。", trade.symbol));
        }
        let mut core = exchange.lock().await;
        self.close_locked(&mut core, &mut trade, "手动平仓", account.settings.max_slippage_percent).await;
        drop(core);
        self.invalidate_balance().await;
        if trade.status == "closing" {
            return Err(trade.error.unwrap_or_else(|| "平仓尚未完成。".into()));
        }
        Ok(trade.public_value())
    }

    /// One pass over active trades: resolve unknown entries, detect exchange-side exits and close expired trades.
    pub async fn check(&self) {
        let _operation = self.operations.lock().await;
        let account = self.account.read().await;
        let Some(exchange) = &account.exchange else {
            return;
        };
        let slippage = account.settings.max_slippage_percent;
        let Ok(active) = self.store.active_trades() else {
            return;
        };
        for row in active {
            let Ok(mut trade) = serde_json::from_value::<Trade>(row) else {
                continue;
            };
            if trade.mode != account.settings.mode || !account.matches_key(trade.account_fingerprint.as_deref()) {
                // A trade from the other account cannot be managed with these keys.
                continue;
            }
            let mut core = exchange.lock().await;
            // 开仓结果还没确定（结果未知，或服务在发单时中断）：先按订单号核对。
            let unresolved = trade.orders.iter().rev().find(|order| order.kind == "entry")
                .is_some_and(|order| matches!(order.status.as_str(), "sending" | "unknown" | "placed") && order.execution.is_none());
            if trade.status == "checking" || (trade.status == "opening" && unresolved) {
                let resolution = self.resolve_entry(&mut core, &mut trade).await;
                let _ = self.settle_entry(&mut core, &mut trade, resolution, slippage).await;
                continue;
            }
            let Ok(position) = trade_position(&mut core, &trade).await else {
                continue;
            };
            if position.abs() == 0.0 {
                if trade.status == "opening" && trade.orders.is_empty() {
                    trade.status = "failed".into();
                    trade.error = Some("服务在开仓过程中中断，交易所没有对应持仓。".into());
                    trade.closed_at = Some(now_ms());
                    let _ = self.save(&trade);
                    continue;
                }
                // 持仓中的交易：第一次看到交易所里没了只记下时间，隔一会儿再看还是没有，才认定已在交易所平掉，
                // 免得一次读错就结束交易、撤掉还需要的止损单。我们自己在平的（平仓中）不用等。
                if trade.status == "open" {
                    let now = now_ms();
                    match trade.exit_seen_at {
                        Some(seen) if now - seen >= EXIT_CONFIRM_MS => {}
                        Some(_) => continue,
                        None => {
                            self.invalidate_reconciliation().await;
                            trade.exit_seen_at = Some(now);
                            let _ = self.save(&trade);
                            continue;
                        }
                    }
                }
                self.finish_exchange_exit(&mut core, &mut trade).await;
            } else if trade.exit_seen_at.take().is_some() {
                // 又看到持仓了：上次是读错。
                let _ = self.save(&trade);
                if now_ms() >= trade.deadline {
                    self.close_locked(&mut core, &mut trade, "持仓到期，限价平仓", slippage).await;
                }
            } else if trade.status == "closing" || now_ms() >= trade.deadline {
                self.close_locked(&mut core, &mut trade, "持仓到期，限价平仓", slippage).await;
            }
        }
        drop(_operation);
    }

    /// The position is gone: one of the protective orders fired (or it was closed by hand).
    pub(super) async fn finish_exchange_exit(&self, core: &mut BinanceusdmCore, trade: &mut Trade) {
        cancel_trigger(core, trade, "stop-loss").await;
        cancel_trigger(core, trade, "take-profit").await;
        self.invalidate_reconciliation().await;
        trade.status = "closed".into();
        trade.exit_reason = Some("仓位已在交易所平掉（来源待核实）".into());
        trade.closed_at = Some(now_ms());
        let _ = self.save(trade);
        self.notify("【平仓】止损或止盈已触发", guard::close_lines(trade), format!("close:{}", trade.id));
    }

    /// Cancels the protective orders and closes whatever position remains with protected limit IOC orders.
    /// 限价内没平完时留在「平仓中」，后台每 5 秒按新报价继续平。
    pub(super) async fn close_locked(&self, core: &mut BinanceusdmCore, trade: &mut Trade, reason: &str, slippage: f64) {
        if trade.status != "closing" {
            self.invalidate_reconciliation().await;
        }
        trade.status = "closing".into();
        let _ = self.save(trade);
        cancel_trigger(core, trade, "stop-loss").await;
        cancel_trigger(core, trade, "take-profit").await;
        let tick = match ensure_market(core, &trade.unified_symbol).await.map(|market| price_tick(&market)) {
            Ok(Some(tick)) => tick,
            Ok(None) => return self.close_problem(trade, "无法读取价格精度".into(), false),
            Err(error) => return self.close_problem(trade, error, false),
        };
        for attempt in 0..=EXIT_ATTEMPTS {
            let remaining = match trade_position(core, trade).await {
                Ok(amount) => amount,
                Err(error) => return self.close_problem(trade, format!("平仓前读取持仓失败：{error}"), false),
            };
            if remaining.abs() == 0.0 {
                break;
            }
            if attempt == EXIT_ATTEMPTS {
                return self.close_problem(
                    trade,
                    format!("限价内没有平完（还剩 {}），后台会按新报价继续平仓", remaining.abs()),
                    true,
                );
            }
            let quote = match book_quote(core, &trade.symbol).await {
                Ok(quote) => quote,
                Err(error) => return self.close_problem(trade, error, false),
            };
            let (side, amount, mut params) = closing_order(trade, remaining);
            let limit = protected_price(side == "buy", quote, slippage, tick);
            let best = if side == "buy" { quote.ask } else { quote.bid };
            let client_id = client_order_id("pgx");
            params["newClientOrderId"] = json!(&client_id);
            match place_limit_ioc(core, &trade.unified_symbol, side, amount, limit, params).await {
                Ok(order) => {
                    let mut exit = order_record("exit", side, amount, None, &order, "filled");
                    // 回应里看不出成交了多少钱时，按订单号查一次完整结果。
                    let mut result = final_execution(&order["info"]);
                    if result.is_none() {
                        if let Ok(Some(queried)) = order_by_client_id(core, &trade.symbol, &client_id).await {
                            result = final_execution(&queried);
                        }
                    }
                    if let Some(execution) = result {
                        if execution.is_none() {
                            exit.status = "expired".into();
                        }
                        exit.average = execution.as_ref().map(Execution::average);
                        exit.execution = execution;
                    }
                    if let Some(problem) = limit_order_mismatch(&order["info"], side, trade.hedged.then(|| trade.side.position_side()), limit, tick) {
                        exit.error = Some(format!("回读不符：{problem}"));
                    }
                    exit.client_id = Some(client_id);
                    exit.price = Some(limit);
                    exit.best = Some(best);
                    trade.orders.push(exit);
                    let _ = self.save(trade);
                }
                Err(failure) => {
                    let mut order = failed_order("exit", side, amount, None, &failure.message);
                    order.client_id = Some(client_id);
                    order.price = Some(limit);
                    if failure.unknown {
                        order.status = "unknown".into();
                    }
                    trade.orders.push(order);
                    let message = if failure.unknown {
                        format!("平仓结果未知（{}），后台会重新读取持仓后继续", failure.message)
                    } else {
                        format!("平仓被拒，请到币安手动处理：{}", failure.message)
                    };
                    return self.close_problem(trade, message, failure.unknown);
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        self.invalidate_reconciliation().await;
        trade.status = "closed".into();
        trade.exit_reason = Some(reason.into());
        trade.exit_price = exit_average(trade).or(trade.exit_price);
        trade.error = None;
        trade.closed_at = Some(now_ms());
        let _ = self.save(trade);
        self.notify("【平仓】", guard::close_lines(trade), format!("close:{}", trade.id));
    }

    /// 平仓没做完：记下原因，留在「平仓中」。`retrying` 表示后台会自动继续。同一笔只提醒一次（按编号去重）。
    fn close_problem(&self, trade: &mut Trade, message: String, retrying: bool) {
        trade.error = Some(message.clone());
        let _ = self.save(trade);
        let mut lines = guard::trade_lines(trade);
        lines.push(message);
        let title = if retrying { "【平仓未完成】后台继续处理" } else { "【平仓失败】请到币安核对" };
        self.notify(title, lines, format!("close-failed:{}", trade.id));
    }
}

/// 所有平仓成交的加权均价。
pub(super) fn exit_average(trade: &Trade) -> Option<f64> {
    let (filled, quote) = trade.orders.iter()
        .filter(|order| order.kind == "exit")
        .filter_map(|order| order.execution.as_ref())
        .fold((0.0, 0.0), |(filled, quote), execution| (filled + execution.filled, quote + execution.quote));
    (filled > 0.0).then(|| quote / filled)
}

/// 开仓前要求的可用保证金余量：所需保证金 × 1.1。
const MARGIN_HEADROOM: f64 = 1.1;

pub(super) fn check_margin(available: Option<f64>, margin: f64) -> TradeResult<f64> {
    let available = available.ok_or("无法确认账户可用保证金，暂停本次开仓。")?;
    let required = margin * MARGIN_HEADROOM;
    if available < required {
        return Err(format!("可用保证金不足：这笔约需 {required:.2} USDT（含 10% 余量），账户可用 {available:.2} USDT。"));
    }
    Ok(available)
}

/// 同一笔盘口预估对应的止损、止盈、往返成本与金额上限。风险预算只约束预估损失。
fn price_terms(intent: &OrderIntent, best: f64, price: f64) -> TradeResult<(f64,f64,f64,f64)> {
    let (stop,target) = if let Some(model) = intent.options.structure {
        let (s,t,problem) = model.distances(price,intent.side,intent.leverage);
        if let Some(reason) = problem {return Err(reason);}
        (s,t)
    } else { (intent.stop_loss_percent,intent.take_profit_percent) };
    let cost = round_trip_cost_percent((price/best - 1.0)*100.0*intent.side.sign());
    let risk = intent.options.risk_usdt;
    let cap = if risk > 0.0 { (risk * 100.0 / (stop + cost)).min(intent.notional) } else { intent.notional };
    Ok((stop,target,cost,cap))
}

/// 通过全部检查后的下单计划。
pub(super) struct Plan {
    pub stop: f64,
    pub target: f64,
    pub unified: String,
    pub tick: f64,
    /// 同一合约的另一方向已有仓位或挂单：杠杆共用，只核对不修改。
    pub shared_leverage: bool,
    pub quote: Quote,
    pub quoted_at: i64,
    pub amount: f64,
    pub limit: f64,
    /// 按现在的盘口吃完这笔数量的预估均价。
    pub expected_price: f64,
    pub notional: f64,
    pub margin: f64,
    /// 已核实的账户可用 USDT。
    pub available: f64,
    /// DepthFit 缩过单时记下原始金额（USDT）。
    pub depth_fitted: Option<f64>,
}

/// Taker 手续费率（%），开平各一次。
pub(super) const TAKER_FEE_PERCENT: f64 = 0.05;

/// 预估双边摩擦成本（%）：开平两次 taker 手续费 + 入场滑点 + 止损出场按 1.5 倍入场滑点预留。
pub(super) fn round_trip_cost_percent(entry_slippage_percent: f64) -> f64 {
    TAKER_FEE_PERCENT * 2.0 + entry_slippage_percent.max(0.0) * 2.5
}

/// 净盈亏比：(止盈 − 成本) / (止损 + 成本)。
pub(crate) fn net_risk_reward(stop_loss_percent: f64, take_profit_percent: f64, cost_percent: f64) -> f64 {
    let risk = stop_loss_percent + cost_percent;
    if risk <= 0.0 { 0.0 } else { (take_profit_percent - cost_percent) / risk }
}

impl Plan {
    pub(super) fn to_value(&self, intent: &OrderIntent, settings: &Settings) -> Value {
        let buy = intent.side.entry() == "buy";
        let best = if buy { self.quote.ask } else { self.quote.bid };
        let sign = intent.side.sign();
        let slippage = (self.expected_price / best - 1.0) * 100.0 * sign;
        let cost = round_trip_cost_percent(slippage);
        let net_rr = net_risk_reward(self.stop, self.target, cost);
        let max_loss = self.notional * (self.stop + cost) / 100.0;
        let mut warnings = Vec::new();
        if intent.options.risk_usdt > 0.0 {
            warnings.push(format!("风险预算 {} USDT，按预计成交价和成本估算。实际成交、跳价和资金费可能使亏损超出预算。",
                guard::trim_number(intent.options.risk_usdt)));
        }
        if let Some(original) = self.depth_fitted {
            warnings.push(format!(
                "盘口较薄，已按 DepthFit 从 {} USDT 自动缩单至约 {} USDT。",
                guard::trim_number(original),
                guard::trim_number((self.notional * 100.0).round() / 100.0)
            ));
        }
        json!({
            "symbol": intent.symbol,
            "side": intent.side,
            "mode": settings.mode,
            "amount": self.amount,
            "bestPrice": best,
            "limitPrice": self.limit,
            "expectedPrice": self.expected_price,
            "expectedSlippagePercent": (slippage * 10_000.0).round() / 10_000.0,
            "maxSlippagePercent": settings.max_slippage_percent,
            "notional": (self.notional * 100.0).round() / 100.0,
            "leverage": intent.leverage,
            "margin": (self.margin * 100.0).round() / 100.0,
            "available": self.available,
            "stopLoss": self.expected_price * (1.0 - sign * self.stop / 100.0),
            "takeProfit": self.expected_price * (1.0 + sign * self.target / 100.0),
            "maxHoldMinutes": intent.max_hold_seconds / 60,
            "confirmRequired": settings.mode == Mode::Live,
            "estimatedCostPercent": (cost * 10_000.0).round() / 10_000.0,
            "netRiskReward": (net_rr * 100.0).round() / 100.0,
            "minNetRiskReward": intent.options.min_net_rr,
            "estimatedMaxLossUsdt": (max_loss * 100.0).round() / 100.0,
            "requiredTargetPercent": intent.options.min_net_rr * (self.stop + cost) + cost,
            "stopLossPercent": self.stop,
            "takeProfitPercent": self.target,
            "depthFitted": self.depth_fitted.is_some(),
            "breakeven1r": intent.options.breakeven_1r,
            "warnings": warnings,
        })
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    #[test]
    fn net_risk_budget_uses_the_same_book_as_the_trigger_distances() {
        let intent = OrderIntent {
            strategy_id:crate::desk::ID.into(), strategy_name:"测试".into(), symbol:"BTCUSDT".into(),
            side: Side::Short, notional:100.0,leverage:2, stop_loss_percent:1.25, take_profit_percent:2.25,
            max_hold_seconds:300,note:String::new(),
            options: EntryOptions {structure:Some(Structure{high:106.0,low:100.0,atr:0.5,follow:false,target_rr:1.8}),
                risk_usdt:1.0,..EntryOptions::default()},
        };
        let (stop,target,cost,cap)=price_terms(&intent,103.1,103.0).unwrap();
        assert!((103.0*(1.0+stop/100.0)-106.309).abs()<1e-8);
        assert!(cost>0.34 && cap<30.0 && target>stop);
        assert!((cap*(cost+stop)/100.0-1.0).abs()<1e-9);
        assert!(price_terms(&intent,107.0,107.0).is_err());
    }
}
