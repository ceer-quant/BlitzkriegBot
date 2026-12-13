# Extensions

Two kinds of plugin live in the kernel, and they are **not** the same thing:

| | Market plugin (`MarketPlugin`) | General extension (`Extension`) |
|:---|:---|:---|
| Purpose | Integrate a **market** (orders + market data + discovery) | Lifecycle hook only (no event input) |
| Contract | `DataFeed` / `MarketDiscovery` / `OrderExecutor` | `on_load` / `on_unload` |
| Capability | Pushes data + takes orders via `MarketHost` | No trading ability (emit/log only) |
| Crate | `extensions/<name>/` (own crate) | compiled into the kernel |
| Example | `extensions/polymarket/` | `extension/builtins.rs::ChainlinkExtension` |

## Current Crates in `extensions/`

| Crate | Category | Notes |
|:---|:---|:---|
| `extensions/polymarket/` | Market plugin | Thin wrapper over official [`rs-clob-client-v2`](https://github.com/Polymarket/rs-clob-client-v2) (`clob::Client` / `clob::ws::Client` / `ctf::Client`), Protocol V2/V3 `position_id` routing, Nex engine adapter (`nex.rs`) & `POLYMARKET_CLOSE_ONLY` cutover guard, gzip `POST /books` fetcher |
| `extensions/kalshi/` | Market plugin | Self-contained REST/signing client (RSA-PSS + token-bucket rate limiter; Kalshi publishes no official Rust SDK) |
| `extensions/predictfun/` | Market plugin | Self-contained REST/EIP-712 client (`alloy` signer + JWT/API-Key auth; predict.fun publishes no official Rust SDK) |
| `extensions/polysimulator/` | Market plugin | Local paper/simulator matching venue following Polymarket orderbooks |
| `extensions/chainlink/` | Data feed | Chainlink RTDS 60s TWAP settlement reference price feed |
| `extensions/binance_spot/` | Data feed | Binance real-time `@trade` spot reference price feed (credential-free, selectable via `BK_SPOT_FEED=binance_spot\|chainlink\|none`) |
| `extensions/notify_telegram/` | Notification | Telegram Bot alert channel (hot-reloadable via `notify.set` / Settings UI) |
| `extensions/notify_clawbot/` | Notification | Weixin ClawBot (iLink Bot) alert channel with QR-code login (hot-reloadable via `notify.set` / Settings UI) |

A market is linked in by a Cargo feature and selected at runtime with
`--market-plugin <name>`. It must depend on `blitzkrieg-bk-contract` only — **never
on `blitzkrieg-core`** (only the composition root `core/blitzkrieg_launcher` links
the extensions; an inverse edge breaks the plugin/kernel boundary, not just forms
a cycle).

> `config.toml` under `extensions/<name>/` **is read**. The kernel parses
> `[meta]` at startup and checks it against the linked extension — a name/version/
> type drift is reported. `[market]`, `[risk]` and `[dependencies]` are recognised
> but have no adapter: they are reported as declared-but-inert rather than acted on
> (market wiring is by Cargo feature + `--market-plugin`, risk limits come from
> SQLite / `BK_RISK_*`, dependencies resolve at build time). Assembly is still by
> Cargo feature; selection is still by CLI. There is no hot reload.

See `docs/rust-core/EXTENSION_GUIDE.md` for the full contract.
