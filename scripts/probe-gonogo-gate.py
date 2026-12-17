#!/usr/bin/env python3
"""Falsifiable GO/NO-GO acceptance gate for 7-day shadow/live probe runs.

Pure standard library (zero external dependencies).
Usage:
    python3 scripts/probe-gonogo-gate.py --trades trades.jsonl [--audit audit.json] [--equity 100.0]
    python3 scripts/probe-gonogo-gate.py --self-test
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from collections import defaultdict
from pathlib import Path
from typing import Any


def load_trades(path: Path) -> list[dict[str, Any]]:
    trades: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as f:
        for line in f:
            raw = line.strip()
            if not raw:
                continue
            trades.append(json.loads(raw))
    return trades


def trade_net_pnl(t: dict[str, Any]) -> float:
    for key in ("net_pnl_usd", "net_pnl", "pnl_usd", "pnl"):
        if key in t and t[key] is not None:
            return float(t[key])
    return 0.0


def trade_strategy(t: dict[str, Any]) -> str:
    return str(t.get("strategy") or "unknown")


def trade_exit_reason(t: dict[str, Any]) -> str:
    return str(t.get("exit_reason") or t.get("reason") or "")


def pearson_corr(xs: list[float], ys: list[float]) -> float:
    n = min(len(xs), len(ys))
    if n < 3:
        return 0.0
    xs_c = xs[:n]
    ys_c = ys[:n]
    mx = sum(xs_c) / n
    my = sum(ys_c) / n
    vx = sum((x - mx) ** 2 for x in xs_c)
    vy = sum((y - my) ** 2 for y in ys_c)
    if vx <= 1e-12 or vy <= 1e-12:
        return 0.0
    cov = sum((x - mx) * (y - my) for x, y in zip(xs_c, ys_c))
    return cov / math.sqrt(vx * vy)


def evaluate_gonogo(
    trades: list[dict[str, Any]],
    *,
    initial_equity: float = 100.0,
    min_trades: int = 30,
    max_drawdown_pct: float = 0.15,
    max_single_loss_pct: float = 0.05,
    max_strategy_corr: float = 0.70,
    min_profit_factor: float = 1.05,
    audit: dict[str, Any] | None = None,
) -> dict[str, Any]:
    checks: list[dict[str, Any]] = []
    pnls = [trade_net_pnl(t) for t in trades]
    n = len(pnls)
    total_pnl = sum(pnls)
    mean_ev = total_pnl / n if n > 0 else 0.0

    gross_win = sum(p for p in pnls if p > 0)
    gross_loss = abs(sum(p for p in pnls if p < 0))
    profit_factor = (gross_win / gross_loss) if gross_loss > 1e-12 else (99.0 if gross_win > 0 else 0.0)
    worst_loss = min(pnls) if pnls else 0.0
    worst_loss_pct = (abs(worst_loss) / initial_equity) if (worst_loss < 0 and initial_equity > 0) else 0.0

    # Equity curve & max drawdown
    equity = initial_equity
    peak = initial_equity
    max_dd = 0.0
    for p in pnls:
        equity += p
        if equity > peak:
            peak = equity
        if peak > 0:
            dd = (peak - equity) / peak
            if dd > max_dd:
                max_dd = dd

    # Naked-leg zero-out detection
    naked_zero_count = 0
    for t in trades:
        if t.get("naked_leg_zero_out") is True:
            naked_zero_count += 1
        elif "naked" in trade_exit_reason(t).lower() and trade_net_pnl(t) < -0.90 * float(t.get("notional_usd", initial_equity)):
            naked_zero_count += 1
    if audit and "naked_leg_zero_count" in audit:
        naked_zero_count = max(naked_zero_count, int(audit["naked_leg_zero_count"]))

    # Ledger consistency delta
    ledger_diff_usd = float(audit.get("ledger_diff_usd", 0.0)) if audit else 0.0

    # Pairwise strategy correlation across aligned trade index buckets (UTC day if available)
    by_strat_day: dict[str, dict[str, float]] = defaultdict(lambda: defaultdict(float))
    all_days: set[str] = set()
    for t in trades:
        s = trade_strategy(t)
        day = str(t.get("day") or t.get("exit_day") or (int(t.get("exit_time", 0)) // 86400 if t.get("exit_time") else "all"))
        by_strat_day[s][day] += trade_net_pnl(t)
        all_days.add(day)
    ordered_days = sorted(all_days)
    strats = sorted(by_strat_day.keys())
    max_corr = 0.0
    max_corr_pair: list[str] = []
    for i in range(len(strats)):
        for j in range(i + 1, len(strats)):
            sa, sb = strats[i], strats[j]
            xs = [by_strat_day[sa].get(d, 0.0) for d in ordered_days]
            ys = [by_strat_day[sb].get(d, 0.0) for d in ordered_days]
            c = abs(pearson_corr(xs, ys))
            if c > max_corr:
                max_corr = c
                max_corr_pair = [sa, sb]

    def add_check(name: str, passed: bool, value: Any, threshold: Any, detail: str) -> None:
        checks.append(
            {
                "name": name,
                "passed": bool(passed),
                "value": value,
                "threshold": threshold,
                "detail": detail,
            }
        )

    add_check(
        "min_sample_size",
        n >= min_trades,
        n,
        f">= {min_trades}",
        f"closed_trades={n}",
    )
    add_check(
        "net_ev_positive",
        n > 0 and mean_ev > 0.0 and profit_factor >= min_profit_factor,
        {"mean_ev_usd": round(mean_ev, 6), "total_pnl_usd": round(total_pnl, 4), "profit_factor": round(profit_factor, 4)},
        f"mean_ev > 0 and PF >= {min_profit_factor}",
        f"net EV per trade={mean_ev:.6f}, PF={profit_factor:.4f}",
    )
    add_check(
        "max_drawdown_cap",
        max_dd <= max_drawdown_pct,
        round(max_dd, 4),
        f"<= {max_drawdown_pct:.4f}",
        f"max_drawdown={max_dd * 100:.2f}%",
    )
    add_check(
        "worst_single_loss_cap",
        worst_loss_pct <= max_single_loss_pct,
        {"worst_loss_usd": round(worst_loss, 4), "pct_equity": round(worst_loss_pct, 4)},
        f"<= {max_single_loss_pct:.4f}",
        f"worst_loss={worst_loss:.4f} ({worst_loss_pct * 100:.2f}% of initial equity)",
    )
    add_check(
        "zero_naked_leg_blowup",
        naked_zero_count == 0,
        naked_zero_count,
        "== 0",
        f"naked_leg_zero_count={naked_zero_count}",
    )
    add_check(
        "ledger_consistency",
        abs(ledger_diff_usd) <= 1e-6,
        round(ledger_diff_usd, 6),
        "== 0",
        f"ledger_diff_usd={ledger_diff_usd:.6f}",
    )
    add_check(
        "strategy_orthogonality",
        max_corr <= max_strategy_corr,
        {"max_abs_corr": round(max_corr, 4), "pair": max_corr_pair},
        f"<= {max_strategy_corr:.2f}",
        f"max |corr|={max_corr:.4f} pair={max_corr_pair}",
    )

    go = all(c["passed"] for c in checks)
    return {
        "verdict": "GO" if go else "NO-GO",
        "go": go,
        "summary": {
            "trades": n,
            "active_strategies": len(strats),
            "total_pnl_usd": round(total_pnl, 4),
            "mean_ev_usd": round(mean_ev, 6),
            "profit_factor": round(profit_factor, 4),
            "max_drawdown_pct": round(max_dd, 4),
            "worst_loss_usd": round(worst_loss, 4),
            "naked_leg_zero_count": naked_zero_count,
            "ledger_diff_usd": round(ledger_diff_usd, 6),
            "max_abs_strategy_corr": round(max_corr, 4),
        },
        "checks": checks,
    }


def _self_test() -> int:
    # 1. Valid GO run (2 orthogonal strategies, positive EV, bounded DD, clean ledger)
    go_trades = []
    for day in range(1, 16):
        go_trades.append({"strategy": "late_drift_5m_maker", "day": f"d{day:02d}", "net_pnl_usd": 1.2 if day % 3 != 0 else -0.5})
        go_trades.append({"strategy": "pair_passive_5m_maker", "day": f"d{day:02d}", "net_pnl_usd": 0.6 if day % 2 == 0 else 0.1})
    res_go = evaluate_gonogo(go_trades, initial_equity=100.0, audit={"ledger_diff_usd": 0.0, "naked_leg_zero_count": 0})
    assert res_go["go"] is True, f"expected GO, got {res_go}"

    # 2. NO-GO: negative EV
    neg_trades = [{"strategy": "a", "day": f"d{i}", "net_pnl_usd": -0.5} for i in range(35)]
    res_neg = evaluate_gonogo(neg_trades, initial_equity=100.0)
    assert res_neg["go"] is False
    assert any(c["name"] == "net_ev_positive" and not c["passed"] for c in res_neg["checks"])

    # 3. NO-GO: naked leg zero-out
    res_naked = evaluate_gonogo(go_trades, initial_equity=100.0, audit={"naked_leg_zero_count": 1})
    assert res_naked["go"] is False
    assert any(c["name"] == "zero_naked_leg_blowup" and not c["passed"] for c in res_naked["checks"])

    # 4. NO-GO: ledger drift
    res_drift = evaluate_gonogo(go_trades, initial_equity=100.0, audit={"ledger_diff_usd": 0.25})
    assert res_drift["go"] is False
    assert any(c["name"] == "ledger_consistency" and not c["passed"] for c in res_drift["checks"])

    # 5. NO-GO: single loss exceeds 5% cap
    tail_trades = list(go_trades) + [{"strategy": "late_drift_5m_maker", "day": "d16", "net_pnl_usd": -8.0}]
    res_tail = evaluate_gonogo(tail_trades, initial_equity=100.0)
    assert res_tail["go"] is False
    assert any(c["name"] == "worst_single_loss_cap" and not c["passed"] for c in res_tail["checks"])

    print("probe-gonogo-gate self-test: PASS (5/5 scenarios)")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="BlitzkriegBot 7-day probe GO/NO-GO gate")
    parser.add_argument("--trades", type=Path, help="Closed trades JSONL path")
    parser.add_argument("--audit", type=Path, help="Optional audit JSON with ledger_diff_usd / naked_leg_zero_count")
    parser.add_argument("--equity", type=float, default=100.0, help="Initial equity in USD")
    parser.add_argument("--min-trades", type=int, default=30)
    parser.add_argument("--max-drawdown-pct", type=float, default=0.15)
    parser.add_argument("--max-single-loss-pct", type=float, default=0.05)
    parser.add_argument("--max-strategy-corr", type=float, default=0.70)
    parser.add_argument("--min-profit-factor", type=float, default=1.05)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.self_test:
        return _self_test()
    if not args.trades:
        parser.error("--trades is required unless --self-test is set")

    trades = load_trades(args.trades)
    audit = json.loads(args.audit.read_text(encoding="utf-8")) if args.audit else None
    report = evaluate_gonogo(
        trades,
        initial_equity=args.equity,
        min_trades=args.min_trades,
        max_drawdown_pct=args.max_drawdown_pct,
        max_single_loss_pct=args.max_single_loss_pct,
        max_strategy_corr=args.max_strategy_corr,
        min_profit_factor=args.min_profit_factor,
        audit=audit,
    )
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0 if report["go"] else 1


if __name__ == "__main__":
    sys.exit(main())
