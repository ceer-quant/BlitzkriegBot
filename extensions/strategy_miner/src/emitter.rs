//! Compliant Lua strategy package emitter & SHA-256 signer.
//!
//! Compiles a `StrategyGenome` into a complete `user_layer/strategies_lua/<id>/`
//! directory: `strategy.lua` (with `common/decimal.lua` embedded verbatim),
//! `manifest.json` (with exact SHA-256 checksum and Shadow-Evolution `tunables`),
//! `blueprint.json` (v2 schema), `README.md`, and `mining_provenance.json`.

use crate::genome::{AssetFilter, ExecutionMode, StrategyGenome};
use crate::screener::ScreenMetrics;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmittedPackage {
    pub name: String,
    pub dir: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiningProvenance {
    pub schema_version: u32,
    pub emitted_at_ms: i64,
    pub genome: StrategyGenome,
    pub screen_metrics: Option<ScreenMetrics>,
}

fn build_signal_expr(g: &StrategyGenome) -> String {
    let mut conds: Vec<String> = Vec::new();
    match g.asset_filter {
        AssetFilter::Any => {}
        AssetFilter::BtcOnly => conds.push("market.asset == 'BTC'".to_string()),
        AssetFilter::EthOnly => conds.push("market.asset == 'ETH'".to_string()),
        AssetFilter::SolOnly => conds.push("market.asset == 'SOL'".to_string()),
        AssetFilter::BtcOrEth => {
            conds.push("(market.asset == 'BTC' or market.asset == 'ETH')".to_string())
        }
        AssetFilter::AltsOnly => conds.push("market.asset ~= 'BTC'".to_string()),
    }
    if let Some(v) = g.min_vol60_bps {
        conds.push(format!("vol60 >= {v:.2}"));
    }
    if let Some(v) = g.max_vol60_bps {
        conds.push(format!("vol60 <= {v:.2}"));
    }
    if let Some(v) = g.min_sr5_bps {
        conds.push(format!("sr5 >= {v:.2}"));
    }
    if let Some(v) = g.min_sr15_bps {
        conds.push(format!("sr15 >= {v:.2}"));
    }
    if let Some(v) = g.min_sr30_bps {
        conds.push(format!("sr30 >= {v:.2}"));
    }
    if let Some(v) = g.min_s_open_bps {
        conds.push(format!("s_open >= {v:.2}"));
    }
    if let Some(v) = g.min_drop25 {
        conds.push(format!("drop25 >= {v:.4}"));
    }
    if let Some(v) = g.max_range25 {
        conds.push(format!("range25 > 0 and range25 <= {v:.4}"));
    }
    if let Some(v) = g.min_above_mean25 {
        conds.push(format!("avg25 ~= nil and mid >= avg25 + {v:.4}"));
    }
    if let Some(v) = g.min_obi {
        conds.push(format!("obi >= {v:.3}"));
    }
    if let Some(v) = g.min_obi_delta15 {
        conds.push(format!("obi_delta15 >= {v:.3}"));
    }
    if let Some(v) = g.min_mom_div_bps {
        conds.push(format!("mom_div >= {v:.2}"));
    }
    if let Some(v) = g.min_btc_sr15_bps {
        conds.push(format!("btc_sr15 >= {v:.2}"));
    }
    if let Some(v) = g.min_eth_sr15_bps {
        conds.push(format!("eth_sr15 >= {v:.2}"));
    }
    if let Some(v) = g.min_sol_sr15_bps {
        conds.push(format!("sol_sr15 >= {v:.2}"));
    }
    if let Some(v) = g.min_btc_open_bps {
        conds.push(format!("btc_open >= {v:.2}"));
    }
    if let Some(v) = g.min_alt_outperform_bps {
        conds.push(format!("(sr15 - btc_sr15) >= {v:.2}"));
    }
    if let Some(v) = g.min_aligned_fav_cnt {
        conds.push(format!("aligned_fav_cnt >= {v}"));
    }
    if conds.is_empty() {
        "true".to_string()
    } else {
        conds.join(" and ")
    }
}

/// Render `strategy.lua` with `decimal_lib` embedded verbatim between the
/// canonical `-- BEGIN common/decimal.lua` / `-- END common/decimal.lua` markers.
pub fn render_strategy_lua(g: &StrategyGenome, decimal_lib: &str) -> String {
    let signal_expr = build_signal_expr(g);
    let reason = g.id.replace('_', "-");
    let desc = g.describe();
    let decimal_block = decimal_lib.trim_end();
    let offset_ticks_default = g.maker_offset_ticks.unwrap_or(1).clamp(1, 3);
    let thesis_rev_default = g.thesis_death_reversal_bps.unwrap_or(6.0).clamp(3.0, 15.0);

    let thesis_death_block = if g.execution_mode.has_thesis_death() {
        format!(
            r#"-- Spot-reversal thesis-death guard for Taker impulse entries.
function bk_thesis_death(pos, _ctx)
    if type(pos) ~= "table" or type(pos.token_id) ~= "string" or type(pos.condition_id) ~= "string" then
        return false
    end
    local round = bk.round()
    if round == nil or type(round.time_left_sec) ~= "number" or round.time_left_sec < 25 then
        return false
    end
    local now_ms = (bk.now_ms and bk.now_ms()) or tonumber(round.now_ms) or 0
    if now_ms <= 0 then return false end
    local params = bk.params() or {{}}
    local rev_bps = num_param(params, "thesis_death_reversal_bps", {thesis_rev_default:.1})
    local markets = bk.markets() or {{}}
    local asset, dir_sign = nil, nil
    for _, m in ipairs(markets) do
        if m.condition_id == pos.condition_id then
            asset = m.asset
            if m.up_token == pos.token_id then
                dir_sign = 1.0
            elseif m.down_token == pos.token_id then
                dir_sign = -1.0
            end
            break
        end
    end
    if asset == nil or dir_sign == nil then return false end
    local sp = record_spot(asset, now_ms)
    if sp == nil then return false end
    local sr15 = spot_ret_bps(asset, sp, now_ms, 15000) * dir_sign
    local sr5 = spot_ret_bps(asset, sp, now_ms, 5000) * dir_sign
    return sr15 <= -rev_bps and sr5 <= -(rev_bps * 0.5)
end"#
        )
    } else {
        "-- Pure 0%-fee Maker-Entry + Hold-to-Settlement:\n-- thesis-death is explicitly opted out so binary contracts settle at $1.00/$0.00\n-- without taker exit fees or mid-round noise stop-outs.\nfunction bk_thesis_death(_pos, _ctx)\n    return false\nend".to_string()
    };

    let mode_param_line = match g.execution_mode {
        ExecutionMode::MakerStepDownPassive => format!(
            "    local maker_offset_ticks = int_param(params, \"maker_offset_ticks\", {offset_ticks_default})"
        ),
        ExecutionMode::MakerHoldToSettlement | ExecutionMode::TakerImpulseHold => String::new(),
    };

    let px_bound_expr = match g.execution_mode {
        ExecutionMode::TakerImpulseHold => "ask >= min_px and ask <= max_px",
        ExecutionMode::MakerHoldToSettlement | ExecutionMode::MakerStepDownPassive => {
            "bid >= min_px and bid <= max_px"
        }
    };

    let entry_emit_block = match g.execution_mode {
        ExecutionMode::MakerHoldToSettlement => format!(
            r#"                                if ({signal_expr}) and bid >= 0.02 and bid < ask then
                                    round_entries[cond] = used + 1
                                    out.entries[#out.entries + 1] = {{
                                        token = tok,
                                        price = fmt_px(bid),
                                        reason = "{reason}",
                                    }}
                                    break
                                end"#
        ),
        ExecutionMode::MakerStepDownPassive => format!(
            r#"                                local limit_px = bid - maker_offset_ticks * 0.01
                                if ({signal_expr}) and limit_px >= 0.02 and limit_px < ask then
                                    round_entries[cond] = used + 1
                                    out.entries[#out.entries + 1] = {{
                                        token = tok,
                                        price = fmt_px(limit_px),
                                        reason = "{reason}",
                                    }}
                                    break
                                end"#
        ),
        ExecutionMode::TakerImpulseHold => format!(
            r#"                                if ({signal_expr}) and ask >= 0.02 and ask <= 0.98 then
                                    round_entries[cond] = used + 1
                                    out.entries[#out.entries + 1] = {{
                                        token = tok,
                                        price = fmt_px(ask),
                                        reason = "{reason}",
                                    }}
                                    break
                                end"#
        ),
    };

    format!(
        r#"-- {id} — {title}
-- Auto-generated by BlitzkriegBot Strategy Mining Engine (gen {gen})
-- {desc}

-- BEGIN common/decimal.lua
{decimal_block}
-- END common/decimal.lua

{thesis_death_block}

local mid_hist = {{}}
local obi_hist = {{}}
local spot_hist = {{}}
local open_spot = {{}}
local round_entries = {{}}
local slot_seen = nil

local function num_param(params, key, fallback)
    local v = params and tonumber(params[key]) or nil
    return v ~= nil and v or fallback
end

local function int_param(params, key, fallback)
    local v = params and tonumber(params[key]) or nil
    return v ~= nil and math.floor(v) or fallback
end

local function fmt_px(p)
    local clamped = math.max(0.01, math.min(0.99, p))
    return string.format("%.2f", math.floor(clamped * 100 + 0.5) / 100)
end

local function record_spot(asset, now_ms)
    if asset == nil or bk.spot == nil or now_ms <= 0 then return nil end
    local sp = tonumber(bk.spot(asset))
    if sp == nil or sp <= 0 then return nil end
    if open_spot[asset] == nil then open_spot[asset] = sp end
    local h = spot_hist[asset]
    if h == nil then h = {{}}; spot_hist[asset] = h end
    local last = h[#h]
    if last == nil or (now_ms - last.t) >= 1000 then
        h[#h + 1] = {{ t = now_ms, p = sp }}
        while #h > 1 and (now_ms - h[1].t) > 65000 do
            table.remove(h, 1)
        end
    end
    return sp
end

local function spot_ret_bps(asset, cur_sp, now_ms, win_ms)
    local h = spot_hist[asset]
    if h == nil or #h < 2 or cur_sp == nil or cur_sp <= 0 then return 0 end
    local ref = h[1].p
    for i = #h, 1, -1 do
        if (now_ms - h[i].t) >= win_ms then
            ref = h[i].p
            break
        end
    end
    if ref == nil or ref <= 0 then return 0 end
    return (cur_sp - ref) / ref * 10000
end

local function spot_open_ret_bps(asset, cur_sp)
    local os_p = open_spot[asset]
    if os_p == nil or os_p <= 0 or cur_sp == nil or cur_sp <= 0 then return 0 end
    return (cur_sp - os_p) / os_p * 10000
end

local function spot_vol_bps(asset, now_ms, win_ms)
    local h = spot_hist[asset]
    if h == nil or #h < 3 then return 0 end
    local lo, hi = nil, nil
    for i = #h, 1, -1 do
        if (now_ms - h[i].t) <= win_ms then
            local p = h[i].p
            if lo == nil or p < lo then lo = p end
            if hi == nil or p > hi then hi = p end
        else
            break
        end
    end
    if lo == nil or hi == nil or lo <= 0 then return 0 end
    return (hi - lo) / lo * 10000
end

local function record_mid(token, mid, now_ms)
    if now_ms == nil or now_ms <= 0 or mid == nil or mid <= 0 then return end
    local h = mid_hist[token]
    if h == nil then h = {{}}; mid_hist[token] = h end
    local last = h[#h]
    if last ~= nil and now_ms < last.t then return end
    if last == nil or (now_ms - last.t) >= 500 then
        h[#h + 1] = {{ t = now_ms, p = mid }}
        while #h > 1 and (now_ms - h[1].t) > 35000 do
            table.remove(h, 1)
        end
    end
end

local function mid_stats(token, now_ms, win_ms)
    local h = mid_hist[token]
    if h == nil or #h < 2 then return nil, nil, nil end
    local lo, hi, sum, cnt = nil, nil, 0, 0
    for i = 1, #h do
        if (now_ms - h[i].t) <= win_ms then
            local p = h[i].p
            if lo == nil or p < lo then lo = p end
            if hi == nil or p > hi then hi = p end
            sum = sum + p
            cnt = cnt + 1
        end
    end
    if cnt < 2 then return nil, nil, nil end
    return lo, hi, sum / cnt
end

local function record_obi(token, obi, now_ms)
    if now_ms == nil or now_ms <= 0 or obi == nil then return end
    local h = obi_hist[token]
    if h == nil then h = {{}}; obi_hist[token] = h end
    local last = h[#h]
    if last ~= nil and now_ms < last.t then return end
    if last == nil or (now_ms - last.t) >= 500 then
        h[#h + 1] = {{ t = now_ms, v = obi }}
        while #h > 1 and (now_ms - h[1].t) > 25000 do
            table.remove(h, 1)
        end
    end
end

local function obi_delta(token, cur_obi, now_ms, win_ms)
    local h = obi_hist[token]
    if h == nil or #h < 2 or cur_obi == nil then return 0 end
    local ref = h[1].v
    for i = #h, 1, -1 do
        if (now_ms - h[i].t) >= win_ms then
            ref = h[i].v
            break
        end
    end
    if ref == nil then return 0 end
    return cur_obi - ref
end

local function held_index()
    local map = {{}}
    local hs = bk.holdings and bk.holdings() or {{}}
    if type(hs) ~= "table" then return map end
    for i = 1, #hs do
        local h = hs[i]
        if type(h) == "table" and type(h.token_id) == "string" then
            map[h.token_id] = h
        end
    end
    return map
end

function bk_on_round(round)
    if round ~= nil and round.slot ~= nil and round.slot ~= slot_seen then
        mid_hist = {{}}
        obi_hist = {{}}
        open_spot = {{}}
        round_entries = {{}}
        slot_seen = round.slot
    end
end

function bk_on_book(update)
    if update == nil or update.symbol == nil or update.mid == nil then return end
    local m = tonumber(update.mid)
    local t = tonumber(update.ts_ms) or (bk.now_ms and bk.now_ms() or 0)
    if m ~= nil and m > 0 and t > 0 then
        record_mid(update.symbol, m, t)
    end
end

function bk_evaluate()
    local out = {{ entries = {{}}, exits = {{}}, breaks = {{}} }}
    local round = bk.round()
    if round == nil or round.slot == nil or round.time_left_sec == nil then return out end
    if slot_seen ~= round.slot then
        mid_hist = {{}}
        obi_hist = {{}}
        open_spot = {{}}
        round_entries = {{}}
        slot_seen = round.slot
    end
    local now_ms = (bk.now_ms and bk.now_ms()) or tonumber(round.now_ms) or 0
    if now_ms <= 0 then return out end

    local params = bk.params() or {{}}
    local min_px = num_param(params, "min_px", {min_px:.2})
    local max_px = num_param(params, "max_px", {max_px:.2})
    local min_tl = int_param(params, "min_time_left", {min_tl})
    local max_tl = int_param(params, "max_time_left", {max_tl})
    local max_spread = num_param(params, "max_spread", {max_spread:.2})
    local max_entries = int_param(params, "max_entries_per_round", {max_entries})
{mode_param_line}

    -- Always record spot & mid across the entire round before time-window filtering
    local markets = bk.markets()
    local spot_now = {{}}
    local up_fav_cnt, dn_fav_cnt = 0, 0
    for _, m in ipairs(markets) do
        spot_now[m.asset] = record_spot(m.asset, now_ms)
        local ub = m.up_token and bk.book(m.up_token) or nil
        local db = m.down_token and bk.book(m.down_token) or nil
        if ub and ub.fresh and tonumber(ub.mid) then
            record_mid(m.up_token, tonumber(ub.mid), now_ms)
            record_obi(m.up_token, tonumber(ub.obi) or 0, now_ms)
            if tonumber(ub.best_bid) and tonumber(ub.best_bid) >= 0.62 then up_fav_cnt = up_fav_cnt + 1 end
        end
        if db and db.fresh and tonumber(db.mid) then
            record_mid(m.down_token, tonumber(db.mid), now_ms)
            record_obi(m.down_token, tonumber(db.obi) or 0, now_ms)
            if tonumber(db.best_bid) and tonumber(db.best_bid) >= 0.62 then dn_fav_cnt = dn_fav_cnt + 1 end
        end
    end

    if round.time_left_sec < min_tl or round.time_left_sec > max_tl then
        return out
    end

    local held = held_index()
    for _, market in ipairs(markets) do
        local sp = spot_now[market.asset]
        local cond = market.condition_id
        local used = (cond ~= nil and round_entries[cond]) or 0
        local up_held = market.up_token ~= nil and held[market.up_token] ~= nil
        local dn_held = market.down_token ~= nil and held[market.down_token] ~= nil
        if cond ~= nil and used < max_entries and not up_held and not dn_held then
            local legs = {{
                {{ token = market.up_token, is_up = true }},
                {{ token = market.down_token, is_up = false }},
            }}
            for i = 1, #legs do
                local tok = legs[i].token
                local is_up = legs[i].is_up
                if tok ~= nil then
                    local book = bk.book(tok)
                    if book ~= nil and book.fresh == true then
                        local bid = tonumber(book.best_bid)
                        local ask = tonumber(book.best_ask)
                        local mid = tonumber(book.mid)
                        local obi = tonumber(book.obi) or 0
                        if bid ~= nil and ask ~= nil and mid ~= nil and {px_bound_expr} then
                            local spread = ask - bid
                            if spread >= 0 and spread <= max_spread then
                                local dir_sign = is_up and 1 or -1
                                local sr5 = spot_ret_bps(market.asset, sp, now_ms, 5000) * dir_sign
                                local sr15 = spot_ret_bps(market.asset, sp, now_ms, 15000) * dir_sign
                                local sr30 = spot_ret_bps(market.asset, sp, now_ms, 30000) * dir_sign
                                local mom_div = sr5 - 0.5 * sr30
                                local s_open = spot_open_ret_bps(market.asset, sp) * dir_sign
                                local vol60 = spot_vol_bps(market.asset, now_ms, 60000)
                                local btc_sr15 = spot_ret_bps("BTC", spot_now["BTC"], now_ms, 15000) * dir_sign
                                local eth_sr15 = spot_ret_bps("ETH", spot_now["ETH"], now_ms, 15000) * dir_sign
                                local sol_sr15 = spot_ret_bps("SOL", spot_now["SOL"], now_ms, 15000) * dir_sign
                                local btc_open = spot_open_ret_bps("BTC", spot_now["BTC"]) * dir_sign
                                local lo25, hi25, avg25 = mid_stats(tok, now_ms, 25000)
                                local drop25 = (hi25 ~= nil) and (hi25 - mid) or 0
                                local range25 = (hi25 ~= nil and lo25 ~= nil) and (hi25 - lo25) or 0
                                local aligned_fav_cnt = is_up and up_fav_cnt or dn_fav_cnt
                                local obi_delta15 = obi_delta(tok, obi, now_ms, 15000)
{entry_emit_block}
                            end
                        end
                    end
                end
            end
        end
    end
    return out
end
"#,
        id = g.id,
        title = g.title,
        gen = g.generation,
        desc = desc,
        decimal_block = decimal_block,
        thesis_death_block = thesis_death_block,
        min_px = g.min_px,
        max_px = g.max_px,
        min_tl = g.min_time_left,
        max_tl = g.max_time_left,
        max_spread = g.max_spread,
        max_entries = g.max_entries_per_round,
        mode_param_line = mode_param_line,
        px_bound_expr = px_bound_expr,
        entry_emit_block = entry_emit_block,
    )
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Emit a complete, SHA-256 signed strategy package under `output_root/<genome.id>/`.
pub fn emit_strategy_package(
    g: &StrategyGenome,
    output_root: &Path,
    decimal_lib: &str,
    screen: Option<&ScreenMetrics>,
    now_ms: i64,
) -> Result<EmittedPackage> {
    let dir = output_root.join(&g.id);
    fs::create_dir_all(&dir).with_context(|| format!("mkdir {}", dir.display()))?;

    let lua_src = render_strategy_lua(g, decimal_lib);
    let sha = sha256_hex(lua_src.as_bytes());
    fs::write(dir.join("strategy.lua"), &lua_src)?;

    let timing_floor = g.min_time_left.clamp(10, 30);
    let entry_maker = g.execution_mode.is_maker();
    let thesis_death = g.execution_mode.has_thesis_death();
    let mut tunables = serde_json::Map::new();
    tunables.insert(
        "min_px".to_string(),
        serde_json::json!({ "type": "decimal", "default": format!("{:.2}", g.min_px), "min": "0.02", "max": "0.95" }),
    );
    tunables.insert(
        "max_px".to_string(),
        serde_json::json!({ "type": "decimal", "default": format!("{:.2}", g.max_px), "min": "0.05", "max": "0.98" }),
    );
    tunables.insert(
        "min_time_left".to_string(),
        serde_json::json!({ "type": "int", "default": g.min_time_left.to_string(), "min": "10", "max": "280" }),
    );
    tunables.insert(
        "max_time_left".to_string(),
        serde_json::json!({ "type": "int", "default": g.max_time_left.to_string(), "min": "30", "max": "295" }),
    );
    tunables.insert(
        "max_spread".to_string(),
        serde_json::json!({ "type": "decimal", "default": format!("{:.2}", g.max_spread), "min": "0.01", "max": "0.15" }),
    );
    tunables.insert(
        "max_entries_per_round".to_string(),
        serde_json::json!({ "type": "int", "default": g.max_entries_per_round.to_string(), "min": "1", "max": "4" }),
    );
    match g.execution_mode {
        ExecutionMode::MakerStepDownPassive => {
            let ticks = g.maker_offset_ticks.unwrap_or(1).clamp(1, 3);
            tunables.insert(
                "maker_offset_ticks".to_string(),
                serde_json::json!({ "type": "int", "default": ticks.to_string(), "min": "1", "max": "3" }),
            );
        }
        ExecutionMode::TakerImpulseHold => {
            let rev = g.thesis_death_reversal_bps.unwrap_or(6.0).clamp(3.0, 15.0);
            tunables.insert(
                "thesis_death_reversal_bps".to_string(),
                serde_json::json!({ "type": "decimal", "default": format!("{rev:.1}"), "min": "3.0", "max": "15.0" }),
            );
        }
        ExecutionMode::MakerHoldToSettlement => {}
    }
    let manifest = serde_json::json!({
        "name": g.id,
        "version": format!("0.{}.0", g.generation + 1),
        "api": "1.0",
        "entry": "strategy.lua",
        "sha256": sha,
        "author": "BlitzkriegBot-StrategyMiner",
        "description": g.describe(),
        "holds_to_settlement": true,
        "entry_maker": entry_maker,
        "gate_exemptions": {
            "timing": true,
            "momentum": true,
            "timing_min_time_left_sec": timing_floor
        },
        "tunables": tunables
    });
    fs::write(
        dir.join("manifest.json"),
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    )?;

    let blueprint = serde_json::json!({
        "version": 2,
        "name": g.id,
        "meta": {
            "description": g.describe(),
            "holds_to_settlement": true,
            "entry_maker": entry_maker,
            "once_per_round": true,
            "thesis_death": thesis_death
        },
        "nodes": [
            { "id": "c_tl_min", "type": "condition", "params": { "field": "tick.time_left_sec", "op": ">=", "value": g.min_time_left } },
            { "id": "c_tl_max", "type": "condition", "params": { "field": "tick.time_left_sec", "op": "<=", "value": g.max_time_left } },
            { "id": "c_px_min", "type": "condition", "params": { "field": "tick.price", "op": ">=", "value": g.min_px } },
            { "id": "c_px_max", "type": "condition", "params": { "field": "tick.price", "op": "<=", "value": g.max_px } },
            { "id": "gate_and", "type": "logic_and", "params": {} },
            { "id": "act_buy", "type": "action_buy", "params": { "budget_ratio": 0.08 } }
        ],
        "edges": [
            { "from": "c_tl_min", "to": "gate_and", "when": true },
            { "from": "c_tl_max", "to": "gate_and", "when": true },
            { "from": "c_px_min", "to": "gate_and", "when": true },
            { "from": "c_px_max", "to": "gate_and", "when": true },
            { "from": "gate_and", "to": "act_buy", "when": true }
        ]
    });
    fs::write(
        dir.join("blueprint.json"),
        format!("{}\n", serde_json::to_string_pretty(&blueprint)?),
    )?;

    let readme = format!(
        "# {}\n\n**Regime:** {}\n**Generation:** {} ({})\n\n{}\n",
        g.id,
        g.regime.label(),
        g.generation,
        g.mutation_note,
        g.describe()
    );
    fs::write(dir.join("README.md"), readme)?;

    let prov = MiningProvenance {
        schema_version: 1,
        emitted_at_ms: now_ms,
        genome: g.clone(),
        screen_metrics: screen.cloned(),
    };
    fs::write(
        dir.join("mining_provenance.json"),
        format!("{}\n", serde_json::to_string_pretty(&prov)?),
    )?;

    Ok(EmittedPackage {
        name: g.id.clone(),
        dir,
        sha256: sha,
    })
}

/// Load `common/decimal.lua` from a Lua strategy directory, falling back to a minimal header
/// when running isolated unit tests outside the repository.
pub fn load_decimal_lib(lua_strategy_dir: &Path) -> String {
    let p = lua_strategy_dir.join("common").join("decimal.lua");
    fs::read_to_string(&p).unwrap_or_else(|_| "-- decimal.lua unavailable in test mode".to_string())
}
