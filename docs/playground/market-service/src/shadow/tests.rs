use super::*;
use crate::checkup::Facts;
use crate::history::Bar;
use crate::report;
use crate::strategy::Rule;

fn facts() -> Facts {
    Facts {
        volume_multiple: Some(8.),
        open_interest_change: Some(2.),
        funding_rate: Some(0.01),
        taker_buy_share: Some(0.73),
        recent_buy_share: Some(0.70),
        btc_change: Some(0.02),
        turnover_24h: Some(1e8),
        basis_percent: Some(0.1),
        pre_move_30m: Some(0.),
        atr_percent: Some(0.6),
        impulse_high: Some(101.),
        impulse_low: Some(96.),
        ..Facts::default()
    }
}

fn signal() -> Value {
    json!({"symbol":"XUSDT","price":99.5,"time":1000,"change":4.0,"seconds":30,"threshold":3,
        "context":{"checkup":checkup::report(&facts(),true)}})
}
fn book() -> Value {
    json!({"bids":[[99.99,100]],"asks":[[100,100]]})
}

fn setup() -> Store {
    let store = Store::open_memory().unwrap();
    let rule = Rule {
        enabled: true,
        ..Rule::default()
    };
    store.save_rule(rule).unwrap();
    store.heartbeat("worker", "connected", 1000).unwrap();
    assert!(store.confirm("a", &signal(), rule, "worker", 0, 1000).unwrap());
    assert!(!store.confirm("a", &signal(), rule, "worker", 0, 1000).unwrap());
    store
}

fn bar(open: f64, low: f64, high: f64, close: f64) -> Bar {
    Bar {
        time: 60_000,
        end: 120_000,
        open,
        low,
        high,
        close,
        quote: 1.,
        taker_quote: 0.,
    }
}

#[tokio::test]
async fn first_book_is_woken_after_context_save_and_cannot_be_taken_by_rechecks() {
    let store = setup();
    store.save_context("a", &signal()["context"], 2000).unwrap();
    tokio::time::timeout(Duration::from_millis(100),store.checkup_ready()).await.unwrap();
    assert!(due_jobs(&store, 2000, false).unwrap().is_empty());
    assert_eq!(due_jobs(&store, 2000, true).unwrap()[0].slot,0);
    assert!(due_jobs(&store, 32_000, true).unwrap().is_empty());
    assert_eq!(due_jobs(&store, 32_000, false).unwrap()[0].slot,30);
}

#[test]
fn appointments_never_backfill_a_missed_quote_or_survive_stop() {
    let store = setup();
    assert_eq!(due_jobs(&store, 1000, true).unwrap()[0].slot, 0);
    let jobs = due_jobs(&store, 32_000, false).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].slot, 30);
    let recent = store.recent_alerts(0).unwrap();
    let history = timeline(&store, &recent).unwrap();
    assert_eq!(history["a"].as_array().unwrap().len(), 6);
    assert_eq!(history["a"][0]["status"], "missed");
    store.save_rule(Rule::default()).unwrap();
    assert!(due_jobs(&store, 61_000, false).unwrap().is_empty());
}

#[test]
fn fresh_flow_flips_side_without_moving_the_original_structure_or_erasing_veto() {
    let mut e = signal();
    let mut fresh = facts();
    fresh.open_interest_change = Some(-2.);
    fresh.taker_buy_share = Some(0.30);
    fresh.impulse_high = Some(115.);
    fresh.pre_move_30m = Some(18.);
    let next = recheck(&e, fresh.clone());
    assert_eq!(next["decision"]["action"], "fade");
    assert_eq!(next["facts"]["impulseHigh"], 101.);
    assert_eq!(next["facts"]["preMove30m"], 0.);
    assert_eq!(e["context"]["checkup"]["decision"]["action"], "chase");
    e["context"]["checkup"] = checkup::report(
        &Facts {
            delisting: true,
            ..facts()
        },
        true,
    );
    assert_eq!(recheck(&e, fresh)["decision"]["action"], "veto");
}

#[test]
fn two_sides_use_one_book_and_never_charge_entry_impact_twice() {
    let config = Config::default();
    let b = json!({"asks":[["100","0.05"],["100.2","1"]],"bids":[["99.98","1"]]});
    let s = snapshot(&signal(), &config, Some(&b), 2000, 8000);
    let chase = &s["chase"];
    assert!(chase["plan"]["price"].as_f64().unwrap() > 100.);
    assert_eq!(s["fade"]["plan"]["price"], 99.98);
    assert_eq!(s["fade"]["admitted"], false);
    assert!(
        (number(&chase["plan"]["costPercent"]).unwrap()
            - number(&chase["remainingCost"]).unwrap()
            - number(&chase["slippage"]).unwrap())
        .abs()
            < 1e-9
    );
    let no_book = snapshot(&signal(), &config, None, 2000, 8000);
    assert_eq!(no_book["chase"]["admitted"], false);
    assert!(no_book["chase"]["plan"].is_null());
    let thin = json!({"asks":[[100,0.02]],"bids":[[99,1]]});
    let reduced = snapshot(&signal(), &config, Some(&thin), 2000, 8000);
    assert_eq!(reduced["chase"]["plan"]["notional"], 1.9);
}

#[test]
fn replay_rejects_lookahead_and_handles_double_touch_gap_and_timeout() {
    let s = snapshot(&signal(), &Config::default(), Some(&book()), 2000, 8000);
    let both = bar(100., 90., 120., 101.);
    let r = replay::settle(&s, &[both]).unwrap();
    assert_eq!(r["chase"]["exit"], "stop");
    assert_eq!(r["fade"]["exit"], "stop");
    assert_eq!(r["chase"]["mfe"], 0.);
    // 按买一 99.99、卖一 100 预留 0.01% 退出价差。
    assert_eq!(r["chase"]["net"], -1.81);
    let gap = replay::settle(&s, &[bar(94., 91., 104., 96.)]).unwrap();
    assert_eq!(gap["chase"]["net"], -6.11);
    assert_eq!(gap["fade"]["exit"], "take");
    let time = replay::settle(&s, &[bar(100., 99.5, 101., 100.6)]).unwrap();
    assert_eq!(time["chase"]["exit"], "time");
    assert_eq!(time["chase"]["mae"], -0.5);
    assert_eq!(time["chase"]["net"], 0.49);
    assert!(replay::settle(&s, &[Bar { time: 8000, ..both }]).is_err());
    assert!(replay::settle(&s, &[]).is_err());
    assert!(replay::complete(&[both], 60_000, 120_000));
    assert!(!replay::complete(&[both, both], 60_000, 180_000));
}

#[test]
fn veto_and_low_rr_are_counterfactuals_only() {
    let mut e = signal();
    e["context"]["checkup"] = checkup::report(
        &Facts {
            delisting: true,
            ..facts()
        },
        true,
    );
    let s = snapshot(&e, &Config::default(), Some(&book()), 2000, 8000);
    assert_eq!(s["chase"]["admitted"], false);
    assert!(replay::settle(&s, &[bar(100., 97., 102., 101.)]).unwrap()["chase"].is_object());
    let mut config = Config::default();
    config.order.min_net_rr = 3.;
    let s = snapshot(&signal(), &config, Some(&book()), 2000, 8000);
    assert_eq!(s["chase"]["reason"], "净盈亏比不足");
    assert_eq!(s["chase"]["admitted"], false);
}

#[test]
fn desk_and_report_use_point_in_time_data_and_count_first_admission_once() {
    let store = setup();
    let config = Config::default();
    let mut e = signal();
    for slot in [0, 30, 60] {
        if slot == 60 {
            e["context"]["checkup"] = recheck(
                &e,
                Facts {
                    open_interest_change: Some(-2.),
                    taker_buy_share: Some(0.31),
                    ..facts()
                },
            );
        }
        let mut sample = snapshot(&e, &config, Some(&book()), 2000 + slot * 1000, 8000 + slot * 1000);
        // 模拟没有计划版本字段的历史记录，仍按原有键名统计。
        sample.as_object_mut().unwrap().remove("planVersion");
        assert!(sample[if slot == 60 { "fade" } else { "chase" }]["admitted"] == true);
        let outcome = replay::settle(
            &sample,
            &[Bar {
                time: 120_000,
                end: 180_000,
                ..bar(100., 99.9, 101., 100.5)
            }],
        )
        .unwrap();
        store
            .db()
            .unwrap()
            .execute(
                "UPDATE spike_observation SET status='done',snapshot=?,outcome=? WHERE alert='a' AND slot=?",
                params![sample.to_string(), outcome.to_string(), slot],
            )
            .unwrap();
    }
    let mut alerts = store.recent_alerts(0).unwrap();
    refresh(&store, &mut alerts, 70_000).unwrap();
    let candidate = desk::candidates_with(&alerts, &config.conditions, &config.order, 70_000);
    assert_eq!(candidate[0]["requiredSide"], "short");
    assert_eq!(candidate[0]["passed"], true);
    assert_eq!(
        store.recent_alerts(0).unwrap()[0]["event"]["context"]["checkup"]["decision"]["action"],
        "chase"
    );
    let history = timeline(&store, &alerts).unwrap();
    assert_eq!(history["a"][2]["decision"]["action"], "fade");
    assert_eq!(history["a"][0]["chase"]["outcome"]["net"], 0.39);
    let opts = report::Options::default();
    let r = report::build_report(&store.db().unwrap(), None, &opts, 100_000).unwrap();
    assert!(report::format_report(&r).contains("首次准入"));
    let stats = &json!(r)["shadow"];
    assert_eq!(stats["first"]["chase/long"]["completed"], 1);
    assert!(stats["first"]["fade/short"].is_null());
    assert_eq!(stats["comparisons"]["T+060s fade · 准入 fade/short"]["samples"], 1);
    store
        .db()
        .unwrap()
        .execute(
            "UPDATE spike_observation SET status='gap',outcome=NULL WHERE slot=0",
            [],
        )
        .unwrap();
    let updated = json!(summary::build(&store.db().unwrap(), None).unwrap());
    assert_eq!(updated["first"]["chase/long"]["completed"], 0);
    assert!(updated["first"]["chase/long"]["meanNet"].is_null());
    assert_eq!(
        store
            .db()
            .unwrap()
            .query_row("SELECT count(*) FROM trade", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn persisted_job_resumes_at_original_price_and_does_not_rewrite_after_stop() {
    let folder = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let file = folder.join("monitor.sqlite");
    let rule = Rule {
        enabled: true,
        ..Rule::default()
    };
    let s = Store::open(&file).unwrap();
    s.save_rule(rule).unwrap();
    s.heartbeat("watch", "connected", 1000).unwrap();
    let mut e = signal();
    let context = e["context"].take();
    s.confirm("a", &e, rule, "watch", 0, 1000).unwrap();
    assert!(due_jobs(&s, 2000, true).unwrap().is_empty());
    s.save_context("a", &context, 7000).unwrap();
    let job = due_jobs(&s, 8000, true).unwrap().remove(0);
    let sample = snapshot(&job.event, &Config::default(), Some(&book()), 8000, 9000);
    record(&s, &job, Some(sample.clone())).unwrap();
    record(&s, &job, None).unwrap();
    drop(s);
    let s = Store::open(&file).unwrap();
    let alerts = s.recent_alerts(0).unwrap();
    assert_eq!(timeline(&s, &alerts).unwrap()["a"][0]["status"], "pending");
    let late = due_jobs(&s, 32_000, false).unwrap().remove(0);
    s.save_rule(Rule::default()).unwrap();
    record(&s, &late, Some(sample.clone())).unwrap();
    replay::save_outcome(&s, "a", 0, 0, Err("暂缺成交".into())).unwrap();
    replay::save_outcome(&s, "a", 0, 1, replay::settle(&sample, &[bar(100., 99., 105., 100.)])).unwrap();
    let timeline = timeline(&s, &alerts).unwrap();
    assert_eq!(timeline["a"][0]["chase"]["price"], 100.);
    assert_eq!(timeline["a"][0]["chase"]["outcome"]["exit"], "take");
    assert_eq!(timeline["a"][1]["status"], "missed");
    drop(s);
    let db = Connection::open_with_flags(&file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let report = report::build_report(&db, None, &report::Options::default(), 100_000).unwrap();
    let stats = &json!(report)["shadow"]["first"]["V1.2 chase/long"];
    assert_eq!(stats["meanNet"], 3.29);
    assert_eq!(stats["riskSamples"], 1);
    assert_eq!(stats["breakevenPairs"], 1);
    assert_eq!(stats["breakevenArmed"], 0);
    assert_eq!(stats["meanBreakevenDelta"], 0.);
    assert_eq!(timeline["a"][0]["planVersion"], "1.2");
    drop(db);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn v11_wait_can_pass_on_new_volume_but_only_while_fresh_and_only_for_chase() {
    let mut e = signal();
    let mut config = Config::default();
    config.conditions.enabled = false;
    config.conditions.require_decision = false;
    let initial = Facts {
        volume_multiple: Some(3.),
        chase: Some(crate::chase::tests::recheck_sample()),
        ..facts()
    };
    e["context"]["checkup"] = checkup::report(&initial, true);
    let candidate = |event: &Value, now, missed: Value| {
        let alerts = [json!({"id":"a","event":event,"missed":missed})];
        desk::candidates_with(&alerts, &config.conditions, &config.order, now).remove(0)
    };
    assert_eq!(e["context"]["checkup"]["decision"]["status"], "wait");
    assert_eq!(candidate(&e, 101_000, Value::Null)["passed"], false);
    e["context"]["checkup"] = recheck(&e, initial);
    assert_eq!(e["context"]["checkup"]["decision"]["status"], "pass");
    let row = candidate(&e, 102_000, Value::Null);
    assert_eq!(row["requiredSide"], "long");
    assert_eq!(row["passed"], true);
    assert_eq!(candidate(&e, 102_000, json!("缺样"))["passed"], false);
    assert_eq!(candidate(&e, 145_000, Value::Null)["passed"], false);
    // 体检通过后仍要按盘口重新定位。100 已退回本次脉冲的起点。
    let erased = snapshot(&e, &config, Some(&book()), 101_000, 102_000);
    assert_eq!(erased["chase"]["admitted"], false);
    assert!(erased["chase"]["plan"]["problem"].is_string());
    let recovered = json!({"bids":[[101.79,100]],"asks":[[101.8,100]]});
    let s = snapshot(&e, &config, Some(&recovered), 101_000, 102_000);
    assert_eq!(s["chase"]["admitted"], true);
    assert_eq!(s["fade"]["admitted"], false);
    assert!(s["fade"]["plan"].is_object());
    assert_eq!(
        snapshot(&e, &config, Some(&recovered), 101_000, 145_000)["chase"]["admitted"],
        false
    );
}

#[test]
fn v11_rejection_survives_missing_slot_and_new_strong_flow() {
    let store = setup();
    let mut e = signal();
    let fresh = Facts {
        chase: Some(crate::chase::tests::recheck_sample()),
        ..facts()
    };
    e["context"]["checkup"] = recheck(
        &e,
        Facts {
            delisting: true,
            ..fresh.clone()
        },
    );
    let s = snapshot(&e, &Config::default(), Some(&book()), 101_000, 102_000);
    store
        .db()
        .unwrap()
        .execute(
            "UPDATE spike_observation SET status='pending',snapshot=? WHERE alert='a' AND slot=30",
            [s.to_string()],
        )
        .unwrap();
    let job = due_jobs(&store, 181_000, false).unwrap().remove(0);
    assert_eq!(job.slot, 180);
    assert_eq!(job.event["observedPeak"], s["checkup"]["facts"]["chase"]["peak"]);
    let latest = recheck(&job.event, fresh);
    assert_eq!(latest["baseDecision"]["action"], "chase");
    assert_eq!(latest["decision"]["status"], "reject");
    assert_eq!(latest["decision"]["setup"], "hard_veto");
    let stats = json!(summary::build(&store.db().unwrap(), None).unwrap());
    assert_eq!(
        stats["comparisons"]["T+030s V1.2 reject · 对照 chase/long"]["samples"],
        1
    );
    assert_eq!(
        timeline(&store, &store.recent_alerts(0).unwrap()).unwrap()["a"][1]["chaseMetrics"]["flow"]["groups"],
        30
    );
}

#[test]
fn net_one_r_control_is_paired_and_uses_only_closed_bars() {
    let s = snapshot(&signal(), &Config::default(), Some(&book()), 2000, 8000);
    let first = bar(100., 99., 102.5, 102.);
    let next = Bar {
        time: 120_000,
        end: 180_000,
        ..bar(102., 98., 102., 99.)
    };
    let base = replay::settle(&s, &[first, next]).unwrap();
    let out = &base["chase"];
    assert_eq!(out["exit"], "stop");
    assert_eq!(out["netR"], -1.);
    assert_eq!(out["breakeven"]["armedAt"], 120_000);
    assert_eq!(out["breakeven"]["net"], 0.);
    assert_eq!(out["breakeven"]["delta"], 1.81);
    let wick = replay::settle(&s, &[Bar { close: 100., ..first }, next]).unwrap();
    assert!(wick["chase"]["breakeven"]["armedAt"].is_null());
    assert_eq!(wick["chase"]["breakeven"]["delta"], 0.);
    let gap = replay::settle(&s, &[first, Bar { open: 99., ..next }]).unwrap();
    assert_eq!(gap["chase"]["breakeven"]["net"], -1.11);
    let rally = replay::settle(
        &s,
        &[
            first,
            Bar {
                open: 104.,
                high: 105.,
                ..next
            },
        ],
    )
    .unwrap();
    assert_eq!(rally["chase"]["breakeven"]["exit"], "take");
    let mut disabled = Config::default();
    disabled.order.breakeven_1r = false;
    let no_control = snapshot(&signal(), &disabled, Some(&book()), 2000, 8000);
    assert!(replay::settle(&no_control, &[first, next]).unwrap()["chase"]["breakeven"].is_null());
    let mut old = s.clone();
    old["chase"]["plan"]
        .as_object_mut()
        .unwrap()
        .remove("activationPercent");
    assert!(replay::settle(&old, &[first, next]).unwrap()["chase"]["breakeven"].is_null());
}

#[test]
fn v12_estimated_loss_and_payout_match_replay_with_depth_and_costs() {
    let mut cfg = Config::default();
    cfg.order.risk_usdt = 0.5;
    cfg.order.notional = 100.;
    let b = json!({"asks":[[100,0.05],[100.1,1]],"bids":[[99.98,1]]});
    let s = snapshot(&signal(), &cfg, Some(&b), 2000, 8000);
    for (name, sign) in [("chase", 1.), ("fade", -1.)] {
        let plan = &s[name]["plan"];
        let price = number(&plan["price"]).unwrap();
        let loss = number(&plan["riskUsdt"]).unwrap();
        let reward = number(&plan["rewardUsdt"]).unwrap();
        assert!(loss <= 0.5 + 1e-9);
        for (direction, expected) in [(-1., -loss), (1., reward)] {
            let extreme = price * (1. + sign * direction * 0.1);
            let r = replay::settle(&s, &[bar(price, price.min(extreme), price.max(extreme), price)]).unwrap();
            assert_eq!(r[name]["netUsdt"], crate::research::round(expected));
        }
    }
}
