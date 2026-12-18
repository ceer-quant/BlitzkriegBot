-- elevated_4asset_vol_sync_maker — Elevated-Vol 4-Asset Full Sync Maker
-- Regime: Elevated (45-230s Left)
-- Elevated-vol Maker (0.46-0.72) when vol60 >= 12 bps and all 4 assets align >= 5 bps (15s) with self >= 8 bps; pure maker TP >= 0.93.

-- BEGIN common/decimal.lua
-- common/decimal.lua — the ONE exact-decimal helper block for every Lua
-- strategy package (#439 candidate 2).
--
-- A decimal is `{ m = mantissa, s = scale }` meaning m / 10^s. Mantissas stay
-- far inside 64-bit integers for every value these strategies handle: prices
-- ≤ 1.0 with ≤ 10 decimals, and host-derived division results capped at 18
-- significant digits on parse (see dec_parse).
--
-- The block each package embeds is the text BETWEEN its
-- `-- BEGIN common/decimal.lua` and `-- END common/decimal.lua` markers —
-- byte-for-byte THIS file. The Lua sandbox has no require/dofile (poisoned in
-- user_layer/lua_runtime/src/sandbox.rs), so packages cannot share code at
-- runtime; the loader contract (§6.4: manifest.sha256 covers the whole entry)
-- means a loader-side injection would change a frozen contract. Embedding +
-- `scripts/lua-decimal-check.mjs` (byte-identity gate) is the honest middle:
-- one source of truth, ten verbatim copies, a gate that refuses divergence.
--
-- EDIT THIS FILE, then run `node scripts/lua-decimal-sync.mjs --apply` — it
-- re-embeds every package and re-signs each manifest's sha256. Never edit a
-- copy inside a package: the gate reds on the next CI run.
--
-- Provenance of the hardened variants (the 2026-09-30 rust_decimal 28-digit
-- mantissa incident, #94233fb9): the host's derived fields (mid/obi/
-- spread_pct are rust_decimal DIVISION results) can carry up to 28
-- significant digits. The pre-hardening copies either indexed POW10 past its
-- 18 entries (dec_cmp/dec_round2 → nil arithmetic → the adapter swallowed the
-- crashed evaluation as "no intents") or parsed the mantissa as a float.
-- dec_parse caps at 18 significant digits, dec_rescale truncates toward -inf
-- when the target scale is BELOW the value's, dec_cmp caps the common scale,
-- and dec_round2/dec_floor2 fall back to float exponentiation only past the
-- POW10 table. For every input with ≤ 18 significant digits — the entire
-- domain these strategies were written for — all functions are bit-identical
-- to the pre-hardening copies.

local POW10 = { [0] = 1 }
for i = 1, 18 do POW10[i] = POW10[i - 1] * 10 end

--- Parse a canonical decimal string ("0.4123", "-0.5", "0"). `nil` on
--- anything else — the caller's nil-guard mirrors the Rust `dec()?` chain.
local function dec_parse(str)
  if type(str) ~= "string" then return nil end
  local t = str:match("^%s*(.-)%s*$")
  if t == "" then return nil end
  local neg = false
  local c = t:sub(1, 1)
  if c == "-" then neg = true; t = t:sub(2)
  elseif c == "+" then t = t:sub(2) end
  local int_part, frac_part = t:match("^(%d*)%.?(%d*)$")
  if not int_part or (int_part == "" and frac_part == "") then return nil end
  -- Host decimals can carry up to 28 significant digits (rust_decimal
  -- division output — obi/spread_pct). Keep the mantissa inside i64 by
  -- capping significant digits at 18: drop frac digits beyond what the
  -- integer part leaves room for. The 1e-12-scale wobble this can add is
  -- orders of magnitude below every threshold compared here.
  local keep = 18 - #int_part
  if #frac_part > keep then frac_part = frac_part:sub(1, keep) end
  local m = tonumber(int_part .. frac_part)
  if m == nil then return nil end
  local s = #frac_part
  if neg and m ~= 0 then m = -m end
  return { m = m, s = s }
end

--- rust_decimal `Display`: scale preserved exactly (zero included).
local function dec_fmt(d)
  local m, s = d.m, d.s
  local neg = m < 0
  if neg then m = -m end
  local digits = tostring(m)
  if s > 0 then
    if #digits <= s then digits = string.rep("0", s - #digits + 1) .. digits end
    return (neg and "-" or "") .. digits:sub(1, #digits - s) .. "." .. digits:sub(#digits - s + 1)
  end
  return (neg and "-" or "") .. digits
end

--- The shared alignment cap of dec_add/dec_sub/dec_cmp. The fee curve is the
--- live path here: `fee_per_share` MULTIPLIES scales (rate.s + 2·2·p.s), so a
--- 4-decimal ask (the venues' real quote grid, e.g. 0.3450) against the
--- legacy rate's 3 puts the fee at scale 19 and an unclamped alignment would
--- rescale both operands past POW10[18] — the mantissa wraps NEGATIVE
--- (9.9e18 > i64 max) before `POW10[total.s]` is even indexed, and the
--- wrapped total would slip every `< max_pair_cost` test. Truncation past
--- the 18th significant digit costs at most 1e-18 USD — orders of magnitude
--- below every threshold compared here (the tightest sits at the 3rd
--- decimal, max_pair_cost = 0.995).
local DEC_MAX_SCALE = 18

local function dec_rescale(d, s)
  -- Total: the host's rust_decimal fields (obi, spread_pct, depth sums) are
  -- DIVISION results carrying up to 28 significant digits, so s can sit
  -- BELOW d.s. Truncate toward -inf in that direction (an 1e-18-scale wobble
  -- is orders of magnitude below every threshold compared here); the
  -- multiply path stays exact while the shift fits POW10.
  if s >= d.s then return d.m * POW10[s - d.s] end
  return d.m // POW10[d.s - s]
end

local function dec_add(a, b)
  local s = math.max(math.min(a.s, DEC_MAX_SCALE), math.min(b.s, DEC_MAX_SCALE))
  return { m = dec_rescale(a, s) + dec_rescale(b, s), s = s }
end

local function dec_sub(a, b)
  local s = math.max(math.min(a.s, DEC_MAX_SCALE), math.min(b.s, DEC_MAX_SCALE))
  return { m = dec_rescale(a, s) - dec_rescale(b, s), s = s }
end

local function dec_mul(a, b)
  return { m = a.m * b.m, s = a.s + b.s }
end

local function dec_cmp(a, b)
  -- Cap the common scale (DEC_MAX_SCALE above): aligning a 28-digit obi
  -- against a 2-digit threshold would want POW10[26], which does not exist.
  -- Truncation past the 18th significant digit cannot flip a comparison
  -- whose tightest threshold sits at the 2nd decimal.
  local s = math.max(math.min(a.s, DEC_MAX_SCALE), math.min(b.s, DEC_MAX_SCALE))
  local am, bm = dec_rescale(a, s), dec_rescale(b, s)
  if am < bm then return -1 elseif am > bm then return 1 else return 0 end
end

--- Floor to the venue's 0.01 share grid (sizes are positive; integer
--- division floors).
local function dec_floor2(d)
  if d.s <= 2 then return { m = d.m * POW10[2 - d.s], s = 2 } end
  local div = POW10[d.s - 2] or 10 ^ (d.s - 2)
  return { m = d.m // div, s = 2 }
end

--- rust_decimal `round_dp(2)` — MidpointNearestEven, the exact `round2`.
--- The kernel's derived fields (mid/obi are rust_decimal RATIOS) can carry
--- up to 28 significant decimals, whose mantissa overflows Lua integers and
--- parses as a float — coerce the tiny result mantissa back to an integer so
--- dec_fmt never prints a float ("93.0").
local function dec_round2(d)
  if d.s <= 2 then return { m = d.m * POW10[2 - d.s], s = 2 } end
  local div = POW10[d.s - 2] or 10 ^ (d.s - 2)
  local q = d.m // div
  local r = d.m - q * div
  local twice = r * 2
  if twice > div or (twice == div and q % 2 == 1) then q = q + 1 end
  q = math.tointeger(q) or q
  return { m = q, s = 2 }
end

local function dec_param(params, name, fallback)
  local raw = params[name]
  if type(raw) ~= "string" then return fallback end
  local d = dec_parse(raw)
  return d or fallback
end

local function int_param(params, name, fallback)
  local raw = params[name]
  if type(raw) ~= "string" then return fallback end
  local n = tonumber(raw)
  if n == nil or n ~= math.floor(n) then return fallback end
  return math.floor(n)
end

-- END common/decimal.lua

-- Pure 0%-fee Maker-Entry + Hold-to-Settlement strategy:
-- thesis-death is explicitly opted out so binary contracts settle at $1.00/$0.00
-- without paying taker exit fees or getting whipsawed by mid-round noise.
function bk_thesis_death(_pos, _ctx)
    return false
end

local mid_hist = {}
local spot_hist = {}
local open_spot = {}
local round_entries = {}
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
    if h == nil then h = {}; spot_hist[asset] = h end
    local last = h[#h]
    if last == nil or (now_ms - last.t) >= 1000 then
        h[#h + 1] = { t = now_ms, p = sp }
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
    if h == nil then h = {}; mid_hist[token] = h end
    local last = h[#h]
    if last ~= nil and now_ms < last.t then return end
    if last == nil or (now_ms - last.t) >= 500 then
        h[#h + 1] = { t = now_ms, p = mid }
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

local function held_index()
    local map = {}
    local hs = bk.holdings and bk.holdings() or {}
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
        mid_hist = {}
        open_spot = {}
        round_entries = {}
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
    local out = { entries = {}, exits = {}, breaks = {} }
    local round = bk.round()
    if round == nil or round.slot == nil or round.time_left_sec == nil then return out end
    if slot_seen ~= round.slot then
        mid_hist = {}
        open_spot = {}
        round_entries = {}
        slot_seen = round.slot
    end
    local now_ms = (bk.now_ms and bk.now_ms()) or tonumber(round.now_ms) or 0
    if now_ms <= 0 then return out end

    local params = bk.params() or {}
    local min_px = num_param(params, "min_px", 0.46)
    local max_px = num_param(params, "max_px", 0.72)
    local tp_px = num_param(params, "tp_px", 0.93)
    local min_tl = int_param(params, "min_time_left", 45)
    local max_tl = int_param(params, "max_time_left", 230)
    local max_spread = num_param(params, "max_spread", 0.05)
    local max_entries = int_param(params, "max_entries_per_round", 1)

    local held = held_index()
    for tok, _ in pairs(held) do
        local hb = bk.book(tok)
        if hb ~= nil and hb.fresh == true then
            local hbid = tonumber(hb.best_bid)
            if hbid ~= nil and hbid >= tp_px then
                out.exits[#out.exits + 1] = {
                    token = tok,
                    reason = "take_profit",
                    use_maker = true,
                }
            end
        end
    end

    local markets = bk.markets()
    local spot_now = {}
    for _, m in ipairs(markets) do
        spot_now[m.asset] = record_spot(m.asset, now_ms)
        local ub = m.up_token and bk.book(m.up_token) or nil
        local db = m.down_token and bk.book(m.down_token) or nil
        if ub and ub.fresh and tonumber(ub.mid) then
            record_mid(m.up_token, tonumber(ub.mid), now_ms)
        end
        if db and db.fresh and tonumber(db.mid) then
            record_mid(m.down_token, tonumber(db.mid), now_ms)
        end
    end

    if round.time_left_sec < min_tl or round.time_left_sec > max_tl then
        return out
    end
    for _, market in ipairs(markets) do
        local sp = spot_now[market.asset]
        local cond = market.condition_id
        local used = (cond ~= nil and round_entries[cond]) or 0
        local up_held = market.up_token ~= nil and held[market.up_token] ~= nil
        local dn_held = market.down_token ~= nil and held[market.down_token] ~= nil
        if cond ~= nil and used < max_entries and not up_held and not dn_held then
            local legs = {
                { token = market.up_token, is_up = true },
                { token = market.down_token, is_up = false },
            }
            for i = 1, #legs do
                local tok = legs[i].token
                local is_up = legs[i].is_up
                if tok ~= nil then
                    local book = bk.book(tok)
                    if book ~= nil and book.fresh == true then
                        local bid = tonumber(book.best_bid)
                        local ask = tonumber(book.best_ask)
                        local mid = tonumber(book.mid)
                        if bid ~= nil and ask ~= nil and mid ~= nil and bid >= min_px and bid <= max_px then
                            local spread = ask - bid
                            if spread >= 0 and spread <= max_spread then
                                local dir_sign = is_up and 1 or -1
                                local sr5 = spot_ret_bps(market.asset, sp, now_ms, 5000) * dir_sign
                                local sr15 = spot_ret_bps(market.asset, sp, now_ms, 15000) * dir_sign
                                local sr30 = spot_ret_bps(market.asset, sp, now_ms, 30000) * dir_sign
                                local sr60 = spot_ret_bps(market.asset, sp, now_ms, 60000) * dir_sign
                                local s_open = spot_open_ret_bps(market.asset, sp) * dir_sign
                                local vol60 = spot_vol_bps(market.asset, now_ms, 60000)
                                local btc_vol60 = spot_vol_bps("BTC", now_ms, 60000)
                                local btc_sr5 = spot_ret_bps("BTC", spot_now["BTC"], now_ms, 5000) * dir_sign
                                local btc_sr15 = spot_ret_bps("BTC", spot_now["BTC"], now_ms, 15000) * dir_sign
                                local eth_sr15 = spot_ret_bps("ETH", spot_now["ETH"], now_ms, 15000) * dir_sign
                                local sol_sr15 = spot_ret_bps("SOL", spot_now["SOL"], now_ms, 15000) * dir_sign
                                local xrp_sr15 = spot_ret_bps("XRP", spot_now["XRP"], now_ms, 15000) * dir_sign
                                local btc_sr30 = spot_ret_bps("BTC", spot_now["BTC"], now_ms, 30000) * dir_sign
                                local eth_sr30 = spot_ret_bps("ETH", spot_now["ETH"], now_ms, 30000) * dir_sign
                                local sol_sr30 = spot_ret_bps("SOL", spot_now["SOL"], now_ms, 30000) * dir_sign
                                local btc_sr60 = spot_ret_bps("BTC", spot_now["BTC"], now_ms, 60000) * dir_sign
                                local eth_sr60 = spot_ret_bps("ETH", spot_now["ETH"], now_ms, 60000) * dir_sign
                                local btc_open = spot_open_ret_bps("BTC", spot_now["BTC"]) * dir_sign
                                local eth_open = spot_open_ret_bps("ETH", spot_now["ETH"]) * dir_sign
                                local sol_open = spot_open_ret_bps("SOL", spot_now["SOL"]) * dir_sign
                                local aligned5 = (btc_sr15 >= 5 and 1 or 0) + (eth_sr15 >= 5 and 1 or 0) + (sol_sr15 >= 5 and 1 or 0) + (xrp_sr15 >= 5 and 1 or 0)
                                local aligned8 = (btc_sr15 >= 8 and 1 or 0) + (eth_sr15 >= 8 and 1 or 0) + (sol_sr15 >= 8 and 1 or 0) + (xrp_sr15 >= 8 and 1 or 0)
                                local aligned10 = (btc_sr15 >= 10 and 1 or 0) + (eth_sr15 >= 10 and 1 or 0) + (sol_sr15 >= 10 and 1 or 0) + (xrp_sr15 >= 10 and 1 or 0)
                                local aligned30_10 = (btc_sr30 >= 10 and 1 or 0) + (eth_sr30 >= 10 and 1 or 0) + (sol_sr30 >= 10 and 1 or 0)
                                local lo25, hi25, avg25 = mid_stats(tok, now_ms, 25000)
                                local drop25 = (hi25 ~= nil) and (hi25 - mid) or 0
                                local rebound25 = (lo25 ~= nil) and (mid - lo25) or 0
                                local range25 = (hi25 ~= nil and lo25 ~= nil) and (hi25 - lo25) or 0
                                local signal_ok = false
                                -- === STRATEGY SPECIFIC SIGNAL ===
                                if vol60 >= 12 and aligned5 >= 4 and sr15 >= 8 then signal_ok = true end
                                -- === END SIGNAL ===
                                if signal_ok and bid >= 0.02 and bid < ask then
                                    round_entries[cond] = used + 1
                                    out.entries[#out.entries + 1] = {
                                        token = tok,
                                        price = fmt_px(bid),
                                        reason = "elevated-4asset-vol-sync",
                                    }
                                    break
                                end
                            end
                        end
                    end
                end
            end
        end
    end
    return out
end
