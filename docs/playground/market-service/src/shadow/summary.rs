//! 每个告警只选第一次准入，先选再看结果。分时对照是同一批告警的重复观察，不能累加。
use super::*;
use crate::research::round;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    alerts: usize,
    missed: usize,
    pending: usize,
    gaps: usize,
    invalid: usize,
    waiting: usize,
    first: BTreeMap<String, Group>,
    comparisons: BTreeMap<String, Group>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Group {
    samples: usize,
    completed: usize,
    mean_net: Option<f64>,
    win_rate: Option<f64>,
    mean_mfe: Option<f64>,
    mean_mae: Option<f64>,
    risk_samples: usize,
    mean_net_r: Option<f64>,
    breakeven_pairs: usize,
    breakeven_armed: usize,
    mean_breakeven_delta: Option<f64>,
    #[serde(skip)]
    sum_r: f64,
    #[serde(skip)]
    sum_delta: f64,
    #[serde(skip)]
    totals: [f64; 4],
}
impl Group {
    fn add(&mut self, out: &Value) {
        self.samples += 1;
        if let (Some(net), Some(mfe), Some(mae)) = (number(&out["net"]), number(&out["mfe"]), number(&out["mae"])) {
            self.completed += 1;
            if let Some(r) = number(&out["netR"]) {
                self.risk_samples += 1;
                self.sum_r += r;
                self.mean_net_r = Some(round(self.sum_r / self.risk_samples as f64));
            }
            if let Some(delta) = number(&out["breakeven"]["delta"]) {
                self.breakeven_pairs += 1;
                self.breakeven_armed += usize::from(out["breakeven"]["armedAt"].is_number());
                self.sum_delta += delta;
                self.mean_breakeven_delta = Some(round(self.sum_delta / self.breakeven_pairs as f64));
            }
            self.totals[0] += net;
            self.totals[1] += if net > 0. { 100. } else { 0. };
            self.totals[2] += mfe;
            self.totals[3] += mae;
            [self.mean_net, self.win_rate, self.mean_mfe, self.mean_mae] =
                self.totals.map(|v| Some(round(v / self.completed as f64)));
        }
    }
}

pub fn build(db: &Connection, since: Option<i64>) -> Result<Summary> {
    let mut summary = Summary::default();
    let mut stmt = db.prepare(
        "SELECT alert,slot,status,snapshot,outcome FROM spike_observation WHERE started>=? ORDER BY alert,slot",
    )?;
    let mut rows = stmt.query([since.unwrap_or(0)])?;
    let mut last = None;
    let mut chosen = false;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if last.as_ref() != Some(&id) {
            last = Some(id);
            chosen = false;
            summary.alerts += 1;
        }
        let slot: i64 = row.get(1)?;
        match row.get::<_, String>(2)?.as_str() {
            "waiting" => summary.waiting += 1,
            "missed" => summary.missed += 1,
            "gap" => summary.gaps += 1,
            "invalid" => summary.invalid += 1,
            "pending" => summary.pending += 1,
            _ => {}
        }
        let Some(raw) = row.get::<_, Option<String>>(3)? else {
            continue;
        };
        let s: Value = serde_json::from_str(&raw)?;
        let outcome: Value = serde_json::from_str(&row.get::<_, Option<String>>(4)?.unwrap_or_else(|| "null".into()))?;
        let action = s["checkup"]["decision"]["action"].as_str().unwrap_or("skip");
        let decision = &s["checkup"]["decision"];
        let version = if s["planVersion"] == "1.2" {
            "V1.2 "
        } else if decision["version"] == "1.1" {
            "V1.1 "
        } else {
            ""
        };
        let signal = decision["status"].as_str().unwrap_or(action);
        let filtered = if !version.is_empty() && signal != "pass" && s["checkup"]["baseDecision"]["action"] == "chase" {
            "（基础顺势）"
        } else {
            ""
        };
        for name in ["chase", "fade"] {
            let leg = &s[name];
            let picked = leg["admitted"] == true;
            let side = leg["side"].as_str().unwrap_or("?");
            let group = if picked {
                "准入"
            } else if action == name {
                "未通过"
            } else {
                "对照"
            };
            let key = format!("T+{slot:03}s {version}{signal}{filtered} · {group} {name}/{side}");
            summary.comparisons.entry(key).or_default().add(&outcome[name]);
            if picked && !chosen {
                summary
                    .first
                    .entry(format!("{version}{name}/{side}"))
                    .or_default()
                    .add(&outcome[name]);
                chosen = true;
            }
        }
    }
    Ok(summary)
}

pub fn render(out: &mut String, summary: &Summary) {
    let s = summary;
    let _ = writeln!(
        out,
        "\n【持续跟踪与影子交易】{} 条告警，待采 {}，错过 {}，缺报价/结构 {}，待结算 {}，行情缺口 {}",
        s.alerts, s.waiting, s.missed, s.invalid, s.pending, s.gaps
    );
    let _ = writeln!(
        out,
        "按采样时的策略参数与公开盘口模拟，成交价代理触发，含预估手续费及滑点，不含资金费。仅已结算路径进入均值。"
    );
    for (label, groups) in [
        ("每条告警首次准入（不重复计入后续复查）", &s.first),
        ("分时对照（同一告警重复观察，不能相加）", &s.comparisons),
    ] {
        let _ = writeln!(out, "{label}");
        let pct = |v: Option<f64>| v.map_or_else(|| "—".into(), |n| format!("{n:.3}%"));
        for (key, g) in groups {
            let risk = g.mean_net_r.map_or_else(String::new, |v| format!("  平均 {v:.3}R"));
            let paired = g.mean_breakeven_delta.map_or_else(String::new, |v| {
                format!(
                    "  保本激活 {}/{}，配对净收益差 {v:+.3} 个百分点",
                    g.breakeven_armed, g.breakeven_pairs
                )
            });
            let _ = writeln!(
                out,
                "  {key}  已结算 {}/{}  净均 {}  胜率 {}  MFE {}  MAE {}{risk}{paired}",
                g.completed,
                g.samples,
                pct(g.mean_net),
                pct(g.win_rate),
                pct(g.mean_mfe),
                pct(g.mean_mae)
            );
        }
    }
}
