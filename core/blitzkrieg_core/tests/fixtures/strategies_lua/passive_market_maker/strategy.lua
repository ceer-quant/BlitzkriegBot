-- passive_market_maker — Deep-Water Passive Market Maker with Inventory Skew
-- and Sub-Second Toxic Flow Protection.
--
-- Design principles:
--   1. Deep-water passive quoting: never races for top-of-book; quotes 2-3 ticks
--      away from midpoint (strictly post-only < best_ask) to capture retail
--      market orders across the spread with zero taker fee.
--   2. Dual-sided complement inventory skew: tracks net UP vs DOWN holdings per
--      condition. Excess UP inventory lowers the UP bid (or pauses UP bidding at
--      max_net_inventory) and tightens the complement DOWN bid (mathematically
--      equivalent to lowering the UP ask price on binary outcome markets) to
--      drive inventory rapidly back to delta-neutral.
--   3. Sub-second toxic flow protection: monitors raw spot jumps (`ASSET:RAW`);
--      a move >= toxic_spot_bps within 1000ms (including 100ms spikes) halts new
--      quotes immediately and emits `breaks` so the kernel cancels resting bids.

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

local spot_ring = {}       -- asset -> { { ts, price }, ... }
local toxic_until = {}     -- asset -> ms timestamp
local slot_seen = nil

local function num_param(params, key, default_val)
    local raw = params[key]
    if raw == nil then return default_val end
    local n = tonumber(raw)
    if n == nil or n ~= n then return default_val end
    return n
end

local function int_param(params, key, default_val)
    local n = num_param(params, key, default_val)
    return math.floor(n + 0.5)
end

local function str_param(params, key, default_val)
    local raw = params[key]
    if raw == nil or raw == "" then return default_val end
    return tostring(raw)
end

local function fmt_px(px)
    local cents = math.floor(px * 100.0 + 0.5)
    if cents < 1 then cents = 1 end
    if cents > 99 then cents = 99 end
    return string.format("0.%02d", cents)
end

local function floor_tick(px)
    return math.floor(px * 100.0 + 1e-9) / 100.0
end

local function asset_allowed(asset, csv)
    if csv == nil or csv == "" or csv == "*" then return true end
    local needle = string.upper(asset)
    for tok in string.gmatch(csv, "[^,;%s]+") do
        if string.upper(tok) == needle then return true end
    end
    return false
end

local function record_raw_spot(asset, now_ms, toxic_bps, cooldown_ms)
    if bk.spot == nil then return false end
    local raw_str = bk.spot(asset .. ":RAW") or bk.spot(asset)
    if raw_str == nil then return false end
    local px = tonumber(raw_str)
    if px == nil or px <= 0 then return false end

    local ring = spot_ring[asset]
    if ring == nil then
        ring = {}
        spot_ring[asset] = ring
    end
    ring[#ring + 1] = { ts = now_ms, p = px }
    -- Keep tight 1200ms rolling window for sub-second (0.1s..1.0s) shock detection.
    local cutoff = now_ms - 1200
    while #ring > 1 and ring[1].ts < cutoff do
        table.remove(ring, 1)
    end
    while #ring > 32 do
        table.remove(ring, 1)
    end

    local min_p, max_p = px, px
    for i = 1, #ring do
        local p = ring[i].p
        if p < min_p then min_p = p end
        if p > max_p then max_p = p end
    end
    if min_p > 0 then
        local jump_bps = ((max_p - min_p) / min_p) * 10000.0
        if jump_bps >= toxic_bps then
            toxic_until[asset] = now_ms + cooldown_ms
            return true
        end
    end
    return (toxic_until[asset] ~= nil and now_ms < toxic_until[asset])
end

local function holdings_by_token()
    local map = {}
    if bk.holdings == nil then return map end
    local list = bk.holdings()
    if type(list) ~= "table" then return map end
    for _, h in ipairs(list) do
        local tok = h.token_id or h.token
        local sh = tonumber(h.shares) or 0
        if tok ~= nil and sh > 0 then
            map[tok] = (map[tok] or 0) + sh
        end
    end
    return map
end

function bk_on_round(round)
    if round == nil or round.slot == nil then return end
    if slot_seen ~= round.slot then
        slot_seen = round.slot
        spot_ring = {}
        toxic_until = {}
    end
end

function bk_on_book(_update)
end

function bk_evaluate()
    local out = { entries = {}, exits = {}, breaks = {} }
    local round = bk.round()
    if round == nil or round.slot == nil or round.time_left_sec == nil then return out end
    if slot_seen ~= round.slot then
        slot_seen = round.slot
        spot_ring = {}
        toxic_until = {}
    end
    local now_ms = (bk.now_ms and bk.now_ms()) or tonumber(round.now_ms) or 0
    if now_ms <= 0 then return out end

    local params = bk.params() or {}
    local offset_ticks = int_param(params, "offset_ticks", 2)
    if offset_ticks < 2 then offset_ticks = 2 end
    if offset_ticks > 4 then offset_ticks = 4 end
    local skew_unit = num_param(params, "skew_unit_shares", 10.0)
    if skew_unit <= 0 then skew_unit = 10.0 end
    local max_net_inv = num_param(params, "max_net_inventory", 30.0)
    local toxic_bps = num_param(params, "toxic_spot_bps", 8.0)
    local toxic_cd_ms = int_param(params, "toxic_cooldown_ms", 5000)
    local min_tl = int_param(params, "min_time_left", 45)
    local max_tl = int_param(params, "max_time_left", 290)
    local min_px = num_param(params, "min_px", 0.15)
    local max_px = num_param(params, "max_px", 0.85)
    local max_spread = num_param(params, "max_spread", 0.12)
    local assets_csv = str_param(params, "assets", "BTC,ETH,SOL,XRP")

    local held = holdings_by_token()
    local markets = bk.markets() or {}

    for _, market in ipairs(markets) do
        local asset = market.asset
        if asset ~= nil and asset_allowed(asset, assets_csv) then
            local toxic = record_raw_spot(asset, now_ms, toxic_bps, toxic_cd_ms)
            local up_tok = market.up_token
            local dn_tok = market.down_token

            if toxic then
                -- Immediate toxic-flow pull: signal kernel to cancel all resting
                -- passive quotes on both legs of this asset.
                if up_tok ~= nil then
                    out.breaks[#out.breaks + 1] = { token = up_tok, broken_price = "0.01" }
                end
                if dn_tok ~= nil then
                    out.breaks[#out.breaks + 1] = { token = dn_tok, broken_price = "0.01" }
                end
            else
                local m_tl = (market.expires_at_ms ~= nil and market.expires_at_ms > 0)
                    and ((market.expires_at_ms - now_ms) / 1000)
                    or round.time_left_sec
                if m_tl >= min_tl and m_tl <= max_tl and up_tok ~= nil and dn_tok ~= nil then
                    local up_held = held[up_tok] or 0
                    local dn_held = held[dn_tok] or 0
                    -- Recycle matched UP + DOWN inventory immediately via 0%-fee
                    -- on-chain CTF complete-set merge back into USDC collateral.
                    if up_held > 0 and dn_held > 0 then
                        out.exits[#out.exits + 1] = { token = up_tok, reason = "merge" }
                        out.exits[#out.exits + 1] = { token = dn_tok, reason = "merge" }
                    end
                    local net_up = up_held - dn_held
                    local skew_ticks = math.floor(math.abs(net_up) / skew_unit)
                    if skew_ticks > 3 then skew_ticks = 3 end

                    local legs = {
                        { token = up_tok, excess = net_up },
                        { token = dn_tok, excess = -net_up },
                    }
                    for i = 1, 2 do
                        local leg = legs[i]
                        -- Halt overweight side once net inventory reaches max_net_inventory.
                        if leg.excess < max_net_inv then
                            local book = bk.book(leg.token)
                            if book ~= nil and book.fresh == true then
                                local bid = tonumber(book.best_bid)
                                local ask = tonumber(book.best_ask)
                                if bid ~= nil and ask ~= nil and bid > 0 and ask > bid then
                                    local spread = ask - bid
                                    local obi = tonumber(book.obi)
                                    local obi_safe = (obi == nil) or (obi >= -0.70)
                                    if spread <= max_spread and obi_safe then
                                        local mid = (bid + ask) * 0.5
                                        -- Base passive offset sits 2-3 ticks away from mid.
                                        -- Inventory skew widens the overweight leg and tightens
                                        -- the balancing complement leg (lowering effective ask).
                                        local eff_offset = offset_ticks
                                        if leg.excess > 0 then
                                            eff_offset = offset_ticks + skew_ticks
                                        elseif leg.excess < 0 then
                                            eff_offset = math.max(1, offset_ticks - skew_ticks)
                                        end
                                        local quote = floor_tick(mid - eff_offset * 0.01)
                                        local max_post_only = floor_tick(ask - 0.01)
                                        if quote > max_post_only then
                                            quote = max_post_only
                                        end
                                        if quote >= min_px and quote <= max_px and quote < ask then
                                            out.entries[#out.entries + 1] = {
                                                token = leg.token,
                                                price = fmt_px(quote),
                                                reason = "passive-mm-deep-quote",
                                            }
                                        end
                                    end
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

-- THESIS DEATH DECLARATION
--   entry thesis : deep-water dual-sided passive market making with complement inventory skew and sub-second toxic-flow pull, recycling matched UP+DOWN pairs via merge
--   death cond 1 : unhedged excess inventory reaches max_net_inventory during an active toxic-flow shock with severe adverse orderbook imbalance (obi <= -0.70)
--   enforcement  : matched pairs remain locked for $1.00 merge; unhedged adverse selection exits when >= 45s remain, else rides to 0%-fee settlement

function bk_thesis_death(h)
    if type(h) ~= "table" or type(h.token_id) ~= "string" or type(h.condition_id) ~= "string" then
        return false
    end
    local round = bk.round()
    if round == nil or type(round.time_left_sec) ~= "number" or round.time_left_sec < 45 then
        return false
    end
    local now_ms = (bk.now_ms and bk.now_ms()) or tonumber(round.now_ms) or 0
    if now_ms <= 0 then return false end

    local markets = bk.markets() or {}
    local asset, counterpart = nil, nil
    for _, m in ipairs(markets) do
        if m.condition_id == h.condition_id then
            asset = m.asset
            if m.up_token == h.token_id then
                counterpart = m.down_token
            elseif m.down_token == h.token_id then
                counterpart = m.up_token
            end
            break
        end
    end
    if asset == nil or counterpart == nil then return false end

    local held = holdings_by_token()
    local my_held = held[h.token_id] or 0
    local other_held = held[counterpart] or 0
    if my_held <= 0 or other_held >= my_held then
        return false
    end

    local params = bk.params() or {}
    local max_net_inv = num_param(params, "max_net_inventory", 30.0)
    if (my_held - other_held) < max_net_inv then
        return false
    end

    local toxic_active = (toxic_until[asset] ~= nil and now_ms < toxic_until[asset])
    if not toxic_active then
        return false
    end

    local book = bk.book(h.token_id)
    if book == nil or book.fresh ~= true then return false end
    local obi = tonumber(book.obi)
    return obi ~= nil and obi <= -0.70
end
