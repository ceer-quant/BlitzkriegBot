#!/usr/bin/env python3
"""
BlitzkriegBot Autonomous 27-Day Walk-Forward Backtest & Clone Auditor
=====================================================================
Audits every Lua strategy in `user_layer/strategies_lua/` against local on-chain
Polymarket 5m CLOB history (`data/onchain/pm5m_30d.jsonl`) and Binance 1m spot
candles (`data/onchain/binance_spot_30d_1m.json`) using strict chronological
70% Train / 30% Strict Blind walk-forward validation (zero lookahead).

Also computes pairwise Jaccard trade overlap on the Strict Blind split to detect
homogeneous clone clusters (default threshold: Jaccard >= 0.75).

Usage:
  python3 scripts/backtest-audit-27d.py
  python3 scripts/backtest-audit-27d.py --clone-threshold 0.55 --json-out /tmp/audit.json
"""
import argparse
import json
import math
import os
import re
import sys
import time
from collections import defaultdict
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent


def load_dataset(pm_file: Path, spot_file: Path, train_ratio: float = 0.70):
    t0 = time.time()
    if not pm_file.exists():
        raise FileNotFoundError(f"Missing Polymarket 5m dataset: {pm_file}")
    if not spot_file.exists():
        raise FileNotFoundError(f"Missing Binance 1m spot dataset: {spot_file}")

    with spot_file.open() as f:
        raw_spot = json.load(f)
    spot_idx = {
        a: {int(r[0] // 1000): (r[1], r[2], r[3], r[4]) for r in rows}
        for a, rows in raw_spot.items()
    }

    mkts = {}
    with pm_file.open() as f:
        for line in f:
            try:
                d = json.loads(line)
            except Exception:
                continue
            if d.get("ph"):
                mkts[(d["asset"], int(d["slot"]))] = d

    slots = sorted({k[1] for k in mkts})
    if not slots:
        raise RuntimeError("No valid markets with price history found.")
    split_slot = slots[int(len(slots) * train_ratio)]

    def get_sp(a, ts):
        c = spot_idx.get(a, {}).get(((ts // 60) - 1) * 60)
        return c[3] if c else None

    def get_op(a, slot):
        c = spot_idx.get(a, {}).get(slot)
        return c[0] if c else None

    def get_1m(a, ts):
        m = spot_idx.get(a, {})
        m1 = ((ts // 60) - 1) * 60
        c1, c2 = m.get(m1), m.get(m1 - 60)
        return ((c1[3] - c2[3]) / c2[3] * 10000.0) if (c1 and c2 and c2[3] > 0) else 0.0

    def get_v3(a, ts):
        m = spot_idx.get(a, {})
        m1 = ((ts // 60) - 1) * 60
        hi = lo = None
        for k in (m1, m1 - 60, m1 - 120):
            c = m.get(k)
            if c:
                hi = c[1] if hi is None or c[1] > hi else hi
                lo = c[2] if lo is None or c[2] < lo else lo
        return ((hi - lo) / lo * 10000.0) if (lo and lo > 0) else 0.0

    train_by_slot = defaultdict(list)
    blind_by_slot = defaultdict(list)

    for (asset, slot), d in mkts.items():
        op = get_op(asset, slot)
        if not op:
            continue
        btc_op, eth_op = get_op("BTC", slot), get_op("ETH", slot)
        sol_op, xrp_op = get_op("SOL", slot), get_op("XRP", slot)
        ph = sorted(d["ph"], key=lambda x: x[0])
        hi_u = lo_u = ph[0][1]
        hi_d = lo_d = 1.0 - ph[0][1]
        rows = []
        for ts, p_up in ph:
            if p_up <= 0.01 or p_up >= 0.99:
                continue
            tl = (slot + 300) - ts
            if tl < 10 or tl > 290:
                continue
            sp = get_sp(asset, ts)
            if not sp:
                continue
            sop_u = (sp - op) / op * 10000.0
            sr1_u = get_1m(asset, ts)
            vol = get_v3(asset, ts)
            b_sp, e_sp = get_sp("BTC", ts), get_sp("ETH", ts)
            s_sp, x_sp = get_sp("SOL", ts), get_sp("XRP", ts)
            b_sop = ((b_sp - btc_op) / btc_op * 10000.0) if (b_sp and btc_op) else 0.0
            e_sop = ((e_sp - eth_op) / eth_op * 10000.0) if (e_sp and eth_op) else 0.0
            s_sop = ((s_sp - sol_op) / sol_op * 10000.0) if (s_sp and sol_op) else 0.0
            x_sop = ((x_sp - xrp_op) / xrp_op * 10000.0) if (x_sp and xrp_op) else 0.0
            b_sr1 = get_1m("BTC", ts)
            e_sr1 = get_1m("ETH", ts)
            ag5_u = sum(1 for v in (b_sop, e_sop, s_sop, x_sop) if v >= 5.0)
            ag5_d = sum(1 for v in (b_sop, e_sop, s_sop, x_sop) if v <= -5.0)
            p_dn = round(1.0 - p_up, 4)
            hi_u, lo_u = max(hi_u, p_up), min(lo_u, p_up)
            hi_d, lo_d = max(hi_d, p_dn), min(lo_d, p_dn)
            for is_up, px, hp, lp, ag5 in [
                (True, p_up, hi_u, lo_u, ag5_u),
                (False, p_dn, hi_d, lo_d, ag5_d),
            ]:
                sgn = 1.0 if is_up else -1.0
                sop = sop_u * sgn
                rows.append((
                    asset, tl, px, sop, sr1_u * sgn, vol,
                    hp - px, px - lp, b_sop * sgn, e_sop * sgn, ag5, 0,
                    b_sr1 * sgn, e_sr1 * sgn, sop / max(vol, 5.0), is_up, d["up_won"]
                ))
        if rows:
            (train_by_slot if slot < split_slot else blind_by_slot)[slot].append((asset, rows))

    elapsed = time.time() - t0
    return train_by_slot, blind_by_slot, len(mkts), len(slots), elapsed


def calc_stats(trades, stake: float = 100.0):
    n = len(trades)
    if n == 0:
        return {"n": 0, "w": 0, "l": 0, "wr": 0.0, "be": 0.0, "edge": 0.0, "pf": 0.0, "net": 0.0, "dd": 0.0, "z": 0.0}
    w = 0
    gp = gl = px_sum = eq = peak = max_dd = 0.0
    for px, won in trades:
        px_sum += px
        if won:
            w += 1
            pnl = stake * (1.0 - px) / px
            gp += pnl
        else:
            pnl = -stake
            gl += stake
        eq += pnl
        peak = max(peak, eq)
        max_dd = max(max_dd, peak - eq)
    wr = 100.0 * w / n
    be = 100.0 * px_sum / n
    pf = gp / gl if gl > 0 else (99.9 if gp > 0 else 0.0)
    p0 = be / 100.0
    z = (wr - be) / (math.sqrt(p0 * (1.0 - p0) / n) * 100.0) if (0 < p0 < 1) else 0.0
    return {
        "n": n, "w": w, "l": n - w,
        "wr": round(wr, 2), "be": round(be, 2), "edge": round(wr - be, 2),
        "pf": round(pf, 2), "net": round(gp - gl, 1), "dd": round(max_dd, 1), "z": round(z, 2),
    }


def _maker_fills_strict_trade_through(rows, start_idx: int, limit_px: float, ttl_sec: int = 15) -> bool:
    """Realistic passive Maker fill model: a resting BUY limit at `limit_px`
    only fills if a subsequent observation within `ttl_sec` trades strictly
    through (`px < limit_px`, capturing queue depletion & adverse selection so
    runaway winners never fabricate phantom 100% fills)."""
    start_tl = rows[start_idx][1]
    for j in range(start_idx + 1, len(rows)):
        dt = start_tl - rows[j][1]
        if dt <= 0:
            continue
        if dt > ttl_sec:
            break
        if rows[j][2] < limit_px:
            return True
    return False


def eval_rule(by_slot, pred, single_best: bool = False, fill_model: str = "realistic", maker_ttl_sec: int = 15):
    """Evaluate a strategy rule strictly causally (zero future lookahead).

    In `single_best` mode, candidates are scanned strictly in chronological
    order (descending `time_left_sec`). At the FIRST timestamp where one or
    more assets trigger, the highest-scoring asset available at THAT exact
    timestamp is chosen — eliminating the prior 15-second lookahead window.

    Under `fill_model == "realistic"` (default), a passive Maker entry only
    books a fill when a subsequent print within `maker_ttl_sec` trades strictly
    through `limit_px`, honestly reflecting adverse selection. Pass
    `fill_model="optimistic"` only to compare against legacy instant-mid fills.
    """
    trades = []
    hit_keys = set()
    for slot in sorted(by_slot.keys()):
        if single_best:
            # Build causal timestamp -> candidates map using ONLY observations
            # already realized at that exact timestamp.
            by_tl = defaultdict(list)
            for asset, rows in by_slot[slot]:
                for idx, r in enumerate(rows):
                    if pred(r):
                        score = (1.0 - r[2]) * 100.0 + r[3] * 0.5 + r[4]
                        by_tl[r[1]].append((score, r[2], r[15] == r[16], asset, r[15], rows, idx))
            chosen = None
            for tl in sorted(by_tl.keys(), reverse=True):
                # Pick highest-scoring trigger at this exact timestamp (causal).
                best_now = max(by_tl[tl], key=lambda c: c[0])
                if fill_model == "optimistic" or _maker_fills_strict_trade_through(
                    best_now[5], best_now[6], best_now[1], ttl_sec=maker_ttl_sec
                ):
                    chosen = best_now
                    break
                # Signal placed a resting order that never filled before TTL/expiry;
                # strategy already spent its round trigger causally.
                break
            if chosen is not None:
                trades.append((chosen[1], chosen[2]))
                hit_keys.add((slot, chosen[3], chosen[4]))
        else:
            for asset, rows in by_slot[slot]:
                for idx, r in enumerate(rows):
                    if pred(r):
                        if fill_model == "optimistic" or _maker_fills_strict_trade_through(
                            rows, idx, r[2], ttl_sec=maker_ttl_sec
                        ):
                            trades.append((r[2], r[15] == r[16]))
                            hit_keys.add((slot, asset, r[15]))
                        break
    return calc_stats(trades), hit_keys


def polymarket_taker_fee_rate(px: float, peak_rate: float = 0.0156) -> float:
    """Polymarket binary-option dynamic taker fee curve peaking at p = 0.50."""
    p = max(0.0, min(1.0, float(px)))
    return max(0.0, peak_rate * 4.0 * p * (1.0 - p))


def compute_capacity_curve(
    trades,
    tiers=(1, 5, 10, 50, 100, 1000),
    top_level_depth: float = 120.0,
    slope_cents_per_100: float = 1.5,
    mode: str = "maker",
    peak_taker_fee_rate: float = 0.0156,
):
    """Evaluate 6-tier Capacity, Slippage, and Liquidity Consumption curves."""
    curve = []
    for tier in tiers:
        q = float(tier)
        gp = gl = total_fees = slip_sum = cons_sum = 0.0
        filled_trades = 0
        total_filled_shares = 0.0
        for item in trades:
            px, won = float(item[0]), bool(item[1])
            if mode == "taker":
                filled = min(q, top_level_depth * 3.0)
                excess = max(0.0, filled - top_level_depth)
                impact = (excess / 100.0) * (slope_cents_per_100 / 100.0)
                eff_px = min(0.99, px + impact)
                slip_bps = ((eff_px - px) / px * 10000.0) if px > 0 else 0.0
                cons_pct = min(100.0, (filled / max(top_level_depth * 3.0, 1e-9)) * 100.0)
                fee = eff_px * filled * polymarket_taker_fee_rate(eff_px, peak_taker_fee_rate)
            else:
                filled = min(q, top_level_depth)
                eff_px = px
                slip_bps = 0.0
                cons_pct = min(100.0, (filled / max(top_level_depth, 1e-9)) * 100.0)
                fee = 0.0
            if filled <= 0:
                continue
            filled_trades += 1
            total_filled_shares += filled
            slip_sum += slip_bps
            cons_sum += cons_pct
            total_fees += fee
            raw_pnl = ((1.0 - eff_px) if won else -eff_px) * filled
            net_pnl = raw_pnl - fee
            if net_pnl >= 0:
                gp += net_pnl
            else:
                gl += -net_pnl

        total_req = q * len(trades)
        fill_rate = (total_filled_shares / total_req) if total_req > 0 else 0.0
        pf = (gp / gl) if gl > 0 else (99.9 if gp > 0 else 0.0)
        net_ev = gp - gl
        curve.append({
            "shares": int(tier) if float(tier).is_integer() else float(tier),
            "fill_rate": round(fill_rate, 4),
            "avg_slippage_bps": round(slip_sum / filled_trades, 2) if filled_trades else 0.0,
            "avg_liquidity_consumption_pct": round(cons_sum / filled_trades, 2) if filled_trades else 0.0,
            "total_fees_usd": round(total_fees, 4),
            "net_ev_usd": round(net_ev, 4),
            "pf": round(pf, 3),
        })

    small_ok = any(p["shares"] <= 10 and p["net_ev_usd"] > 0 and p["pf"] > 1.0 for p in curve)
    large_bad = any(
        p["shares"] >= 100
        and (p["net_ev_usd"] <= 0 or p["fill_rate"] < 0.25 or p["avg_liquidity_consumption_pct"] > 50.0)
        for p in curve
    )
    max_viable = max(
        (p["shares"] for p in curve if p["net_ev_usd"] > 0 and p["pf"] > 1.2 and p["fill_rate"] >= 0.30),
        default=0,
    )
    return {
        "tiers": curve,
        "max_viable_shares": max_viable,
        "low_capacity_trap": bool(small_ok and large_bad),
    }


def run_self_test() -> None:
    """Deterministic regression check proving zero 15s lookahead, honest
    adverse-selection Maker fill physics, and 6-tier capacity trap detection."""
    # Row layout: (asset, tl, px, sop, sr1, vol, drop, reb, b_sop, e_sop, ag5, 0, b_sr1, e_sr1, snr, is_up, up_won)
    def mk_row(asset, tl, px, sop, up_won):
        return (asset, tl, px, sop, 1.0, 10.0, 0.0, 0.0, sop, sop, 4, 0, 1.0, 1.0, 1.0, True, up_won)

    # 1. Causality check: BTC triggers earlier (tl=100, low score) and fills;
    #    ETH triggers 10s later (tl=90, much higher score). Causal single_best
    #    MUST choose BTC (never peek 10s into the future for ETH).
    by_slot = {
        1000: [
            ("BTC", [mk_row("BTC", 100, 0.85, 10.0, True), mk_row("BTC", 95, 0.83, 10.0, True)]),
            ("ETH", [mk_row("ETH", 90, 0.70, 50.0, True), mk_row("ETH", 85, 0.68, 50.0, True)]),
        ]
    }
    st, keys = eval_rule(by_slot, lambda r: True, single_best=True, fill_model="realistic")
    assert st["n"] == 1 and (1000, "BTC", True) in keys, f"causal violation: {keys}"

    # 2. Adverse-selection fill check: runaway winner (0.85 -> 0.90 -> 0.96)
    #    NEVER fills a passive Maker bid at 0.85; reversing loser (0.85 -> 0.82 -> 0.10)
    #    DOES fill and books the loss.
    by_slot_as = {
        1000: [("BTC", [mk_row("BTC", 100, 0.85, 10.0, True), mk_row("BTC", 95, 0.90, 12.0, True), mk_row("BTC", 90, 0.96, 15.0, True)])],
        1300: [("BTC", [mk_row("BTC", 100, 0.85, 10.0, False), mk_row("BTC", 95, 0.82, 5.0, False), mk_row("BTC", 90, 0.20, -20.0, False)])],
    }
    opt_st, _ = eval_rule(by_slot_as, lambda r: r[1] == 100, single_best=False, fill_model="optimistic")
    real_st, _ = eval_rule(by_slot_as, lambda r: r[1] == 100, single_best=False, fill_model="realistic")
    assert opt_st["n"] == 2 and opt_st["w"] == 1, f"optimistic should book both: {opt_st}"
    assert real_st["n"] == 1 and real_st["w"] == 0, f"realistic must skip runaway winner and fill adverse loser: {real_st}"

    # 3. 6-tier capacity curve & low-capacity trap detection check.
    sample_trades = [(0.55, True), (0.55, True), (0.55, True), (0.55, False), (0.55, False)]
    cap = compute_capacity_curve(
        sample_trades,
        tiers=(1, 5, 10, 50, 100, 1000),
        top_level_depth=25.0,
        slope_cents_per_100=12.0,
        mode="taker",
    )
    assert len(cap["tiers"]) == 6
    assert cap["tiers"][0]["avg_slippage_bps"] == 0.0
    assert cap["tiers"][4]["avg_slippage_bps"] > cap["tiers"][0]["avg_slippage_bps"]
    assert cap["tiers"][5]["fill_rate"] < 0.25
    assert cap["low_capacity_trap"] is True, f"expected low_capacity_trap: {cap}"
    print("backtest-audit-27d self-test PASS: causal single_best + strict trade-through + 6-tier capacity curve verified")


def parse_lua_strategy(strat_dir: Path):
    lp = strat_dir / "strategy.lua"
    mp = strat_dir / "manifest.json"
    if not lp.exists() or not mp.exists():
        return None
    code = lp.read_text()
    m = re.search(r"-- === STRATEGY SPECIFIC SIGNAL ===\n(.*?)\n[ \t]*-- === END SIGNAL ===", code, re.S)
    if not m:
        return None
    sig = m.group(1)
    man = json.loads(mp.read_text())
    tun = man.get("tunables", {})
    min_px = float(tun["min_px"]["default"])
    max_px = float(tun["max_px"]["default"])
    min_tl = int(tun["min_time_left"]["default"])
    max_tl = int(tun["max_time_left"]["default"])
    single_best = ("best_cand" in code) or ("best_entry" in code) or ("round_traded" in code)
    anti_knife = ("eff_max_px" in code)

    vlo = float(x.group(1)) if (x := re.search(r"vol60\s*>=\s*([0-9.]+)", sig)) else 0.0
    vhi = float(x.group(1)) if (x := re.search(r"vol60\s*<=\s*([0-9.]+)", sig)) else 999.0
    d_lo = float(x.group(1)) if (x := re.search(r"drop(?:25|_round)\s*>=\s*([0-9.]+)", sig)) else 0.0
    r_lo = float(x.group(1)) if (x := re.search(r"rebound(?:25|_round)\s*>=\s*([0-9.]+)", sig)) else 0.0
    sr_lo = float(x.group(1)) if (x := re.search(r"\bsr(?:30|60)\s*>=\s*(-?[0-9.]+)", sig)) else -999.0
    sop_lo = float(x.group(1)) if (x := re.search(r"\bs_open\s*>=\s*(-?[0-9.]+)", sig)) else -999.0
    bsr_lo = float(x.group(1)) if (x := re.search(r"\bbtc_sr60\s*>=\s*(-?[0-9.]+)", sig)) else -999.0
    esr_lo = float(x.group(1)) if (x := re.search(r"\beth_sr60\s*>=\s*(-?[0-9.]+)", sig)) else -999.0
    bop_lo = float(x.group(1)) if (x := re.search(r"\bbtc_open\s*>=\s*(-?[0-9.]+)", sig)) else -999.0
    snr_lo = float(x.group(1)) if (x := re.search(r"(?:\bsnr|\(?s_open\s*/\s*math\.max\(vol60,\s*5(?:\.0)?\)\)?)\s*>=\s*([0-9.]+)", sig)) else -999.0
    ag5_lo = int(x.group(1)) if (x := re.search(r"\bagree5\s*>=\s*([0-9]+)", sig)) else 0
    alt_only = ('"SOL"' in sig and '"XRP"' in sig)
    maj_only = ('"BTC"' in sig and '"ETH"' in sig)
    single_asset = None
    if not alt_only and not maj_only:
        ma = re.search(r'asset\s*==\s*"(BTC|ETH|SOL|XRP)"', sig)
        if ma:
            single_asset = ma.group(1)
    up_only = "is_up == true" in sig
    dn_only = "is_up == false" in sig

    def pred(r):
        eff_max = 0.94 if (anti_knife and r[1] > 45 and max_px > 0.94) else max_px
        if not (min_px <= r[2] <= eff_max and min_tl <= r[1] <= max_tl):
            return False
        if not (vlo <= r[5] <= vhi):
            return False
        if r[6] < d_lo or r[7] < r_lo:
            return False
        if r[4] < sr_lo or r[3] < sop_lo:
            return False
        if r[12] < bsr_lo or r[13] < esr_lo or r[8] < bop_lo or r[14] < snr_lo or r[10] < ag5_lo:
            return False
        if alt_only and r[0] not in ("SOL", "XRP"):
            return False
        if maj_only and r[0] not in ("BTC", "ETH"):
            return False
        if single_asset is not None and r[0] != single_asset:
            return False
        if up_only and r[15] is not True:
            return False
        if dn_only and r[15] is not False:
            return False
        return True

    return {
        "name": strat_dir.name,
        "single_best": single_best,
        "px": f"{min_px:.2f}-{max_px:.2f}",
        "tl": f"{min_tl}-{max_tl}s",
        "pred": pred,
    }


def main():
    ap = argparse.ArgumentParser(description="BlitzkriegBot 27-day Walk-Forward Backtest & Clone Auditor")
    ap.add_argument("--data-dir", default=str(REPO_ROOT / "data/onchain"))
    ap.add_argument("--strategies-dir", default=str(REPO_ROOT / "user_layer/strategies_lua"))
    ap.add_argument("--train-ratio", type=float, default=0.70)
    ap.add_argument("--clone-threshold", type=float, default=0.55)
    ap.add_argument("--min-wr", type=float, default=80.0)
    ap.add_argument("--min-pf", type=float, default=1.15)
    ap.add_argument("--min-z", type=float, default=0.50)
    ap.add_argument("--fill-model", choices=["realistic", "optimistic"], default="realistic")
    ap.add_argument("--maker-ttl-sec", type=int, default=15)
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()

    if args.self_test:
        run_self_test()
        return

    data_dir = Path(args.data_dir)
    strat_root = Path(args.strategies_dir)
    train_by_slot, blind_by_slot, n_mkts, n_slots, elapsed = load_dataset(
        data_dir / "pm5m_30d.jsonl",
        data_dir / "binance_spot_30d_1m.json",
        train_ratio=args.train_ratio,
    )
    print(f"Loaded {n_mkts} markets across {n_slots} slots ({len(train_by_slot)} train / {len(blind_by_slot)} blind) in {elapsed:.1f}s")

    audited = []
    non_std = []
    for entry in sorted(strat_root.iterdir()):
        if not entry.is_dir() or entry.name == "common":
            continue
        parsed = parse_lua_strategy(entry)
        if parsed is None:
            non_std.append(entry.name)
            continue
        tr, _ = eval_rule(
            train_by_slot,
            parsed["pred"],
            single_best=parsed["single_best"],
            fill_model=args.fill_model,
            maker_ttl_sec=args.maker_ttl_sec,
        )
        bl, bk = eval_rule(
            blind_by_slot,
            parsed["pred"],
            single_best=parsed["single_best"],
            fill_model=args.fill_model,
            maker_ttl_sec=args.maker_ttl_sec,
        )
        tot_n = tr["n"] + bl["n"]
        tot_wr = round(100.0 * (tr["w"] + bl["w"]) / tot_n, 2) if tot_n else 0.0
        tot_net = round(tr["net"] + bl["net"], 1)
        passed = (
            tr["wr"] >= args.min_wr
            and bl["wr"] >= args.min_wr
            and bl["pf"] >= args.min_pf
            and bl["net"] > 0
            and bl["z"] >= args.min_z
        )
        audited.append({
            "name": parsed["name"],
            "mode": "SB" if parsed["single_best"] else "PM",
            "px": parsed["px"],
            "tl": parsed["tl"],
            "tr": tr,
            "bl": bl,
            "tot_wr": tot_wr,
            "tot_net": tot_net,
            "passed": passed,
            "bl_keys": bk,
        })

    print(f"\nNon-standard core strategies ({len(non_std)}): {', '.join(non_std)}")
    print(f"5m Maker strategies audited: {len(audited)} | Passing: {sum(1 for a in audited if a['passed'])}/{len(audited)}\n")

    audited.sort(key=lambda x: (-x["bl"]["pf"], -x["bl"]["net"]))
    for a in audited:
        tr, bl = a["tr"], a["bl"]
        tag = "PASS" if a["passed"] else "FAIL"
        print(
            f"  [{tag}] {a['name']:34s} [{a['mode']}] {a['px']} {a['tl']:8s} | "
            f"TR n={tr['n']:4d} WR={tr['wr']:5.1f}% PF={tr['pf']:4.2f} | "
            f"BL n={bl['n']:4d} WR={bl['wr']:5.1f}% BE={bl['be']:5.1f}% PF={bl['pf']:4.2f} "
            f"net={bl['net']:+6.0f} dd={bl['dd']:4.0f} z={bl['z']:+4.2f} | 27d={a['tot_net']:+7.0f}"
        )

    # Pairwise Jaccard clone check
    max_j = (0.0, "", "")
    clones = []
    for i in range(len(audited)):
        for j in range(i + 1, len(audited)):
            ka, kb = audited[i]["bl_keys"], audited[j]["bl_keys"]
            jac = len(ka & kb) / len(ka | kb) if (ka | kb) else 0.0
            if jac > max_j[0]:
                max_j = (jac, audited[i]["name"], audited[j]["name"])
            if jac >= args.clone_threshold:
                clones.append((jac, audited[i]["name"], audited[j]["name"]))

    print(f"\nPairwise Blind Jaccard check ({len(audited)*(len(audited)-1)//2} pairs): max = {max_j[0]:.2f} ({max_j[1]} <-> {max_j[2]})")
    if clones:
        print(f"  WARNING: {len(clones)} pair(s) >= {args.clone_threshold:.2f}:")
        for jac, n1, n2 in sorted(clones, reverse=True):
            print(f"    J={jac:.2f}: {n1} <-> {n2}")
    else:
        print(f"  ZERO-CLONE PASS: all pairs strictly below {args.clone_threshold:.2f}.")

    if args.json_out:
        out = {
            "markets": n_mkts,
            "slots": n_slots,
            "non_standard": non_std,
            "max_jaccard": {"value": round(max_j[0], 4), "a": max_j[1], "b": max_j[2]},
            "strategies": [
                {k: v for k, v in a.items() if k != "bl_keys"}
                for a in audited
            ],
        }
        Path(args.json_out).write_text(json.dumps(out, indent=2))
        print(f"Wrote JSON report to {args.json_out}")

    failed = [a["name"] for a in audited if not a["passed"]]
    if failed or clones:
        sys.exit(1)


if __name__ == "__main__":
    main()
