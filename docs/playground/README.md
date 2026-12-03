# CCXT Playground

An online IDE that runs [CCXT](https://github.com/ccxt/ccxt) against **live public
exchange endpoints** in multiple languages, with an AI assistant that writes the
code for you.

- **Languages:** TypeScript, Python, PHP, **Go**, **C#** and **Java** all run
  in the playground. The AI assistant writes code for all six.
  - TypeScript runs natively on Node (`--experimental-transform-types`, no tsc) — so
    `enum`/`namespace`/parameter properties work, but types are erased, not checked.
  - Go (~2–3s/run), C# (~3–4s/run) and Java (~1s/run) compile each run, but only
    the user's file recompiles against a pre-resolved ccxt, so they stay fast.
- **Editor:** Monaco (the VS Code editor) with syntax highlighting per language,
  and **CCXT IntelliSense for TypeScript** — `exchange.` autocompletes every unified
  method with signatures and JSDoc. This uses Monaco's built-in TypeScript
  service (no language server): `/api/ccxt-types` serves CCXT's base `.d.ts`
  files plus a synthetic module entry typing each exchange as `Exchange`, which
  the editor loads via `addExtraLib` (`components/Editor.tsx`). Semantic
  autocomplete for Python/PHP/Go/C#/Java would require a real LSP per language.
- **Execution:** a backend executor spawns the real interpreter for each language
  using a pinned CCXT install, so you get real responses from real exchanges.
- **AI assistant:** streamed from the chat-completions endpoint in
  `PLAYGROUND_AI_URL`; every code answer covers all six languages at once — the
  sidebar shows **only** the language tab you have selected (Insert ready as soon
  as that block finishes streaming). One Insert files that tab immediately; the
  other languages fill their editor buffers silently in the background. The
  playground holds no inference credential: it posts `{stream, messages}` and
  streams the reply back, so the endpoint owns the backend and its keys.

## Quick start

On Windows, double-click `start-playground.cmd` at the repository root. It
requires Node.js 24 or later with npm for the first dependency installation.
You can also extract the Windows Node.js ZIP so that `node.exe` and
`node_modules/npm` are directly under `docs/playground/runtime/node`.
When the Rust service is ready, open the quant workbench at <http://127.0.0.1:3000/>.
Use `start-playground.cmd 3002` for a different port. The older `monitor` and
`rust` arguments mean the same thing now.

> **量化工作台（本机）**：`node scripts/start-rust-markets.mjs` 只起 Rust 服务，工作台的页面和接口都由它提供，
> 打开 <http://127.0.0.1:3000>（`PLAYGROUND_WORKBENCH_PORT` 可改）。需要代码运行器时加 `--with-playground`，
> 它在 <http://127.0.0.1:3001>（`PLAYGROUND_PORT` 可改）。工作台的说明见下面「量化工作台」一节。

### Rust market backend

On Windows x64 the launcher first looks for
`docs/playground/market-service/bin/win32-x64/playground-market-service.exe`.
The release executable embeds its Rust and C runtime dependencies. A matching
binary also works with the `monitor` command. A source checkout automatically
builds the backend when the executable is missing or its Rust sources or bundled
data snapshots are newer. This uses a current stable Rust toolchain and Windows
C/C++ build tools. Set `PLAYGROUND_BUILD_RUST=1` before launching to force the
source build. When the workspace toolchain and Cargo cache are installed under
`tmp/playground-rustup` and `tmp/playground-cargo`, the Windows launcher uses
them. Set `RUSTUP_TOOLCHAIN` to select a different installed toolchain.

To produce a Windows x64 release from the repository root with PowerShell:

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release --locked --target x86_64-pc-windows-msvc --manifest-path docs/playground/market-service/Cargo.toml
New-Item -ItemType Directory -Force docs/playground/market-service/bin/win32-x64 | Out-Null
Copy-Item docs/playground/market-service/target/x86_64-pc-windows-msvc/release/playground-market-service.exe docs/playground/market-service/bin/win32-x64/
```

The launcher runs the Rust service on `127.0.0.1:3000` with a fresh local token.
The Rust service serves the workbench page itself (`market-service/web/`) and
embeds the token in it, so nothing else is needed. It reuses existing SQLite
monitoring records, trading settings and DingTalk settings. Stop any monitor from
an earlier version before starting the Rust service against the same database.

You can also run the Rust service alone from `docs/playground`:
`cargo run --locked --manifest-path market-service/Cargo.toml`. It reads `.env.local`
and `.env` from the current directory, defaults to local mode on `127.0.0.1:3000`
and generates a token when `PLAYGROUND_MARKET_SERVICE_TOKEN` is unset.
The Rust service reads `HTTPS_PROXY`, `PLAYGROUND_MONITOR_DB`, and DingTalk
environment values from its own process. The live Binance stream supports direct
TLS and unauthenticated HTTP CONNECT proxies, including the Windows system proxy
used by the launcher. The Binance USDⓈ-M REST requests use the repository's CCXT
Rust SDK.

Next.js now only serves the multi-language code runner (`--with-playground`
locally, `--production` in Docker). The old Next.js workbench and its `/api`
proxies to Rust were removed in 2026-12.

In development, source changes are applied by Fast Refresh. Development
uses `.next-dev` and production builds use `.next`, so running a production
build does not overwrite assets served by the development server.

```bash
cd docs/playground
npm install
npm run setup-runtimes        # optional but recommended (see below)
cp .env.example .env.local    # set PLAYGROUND_AI_URL for the AI panel
node scripts/start-rust-markets.mjs                    # 量化工作台 http://127.0.0.1:3000
node scripts/start-rust-markets.mjs --with-playground  # 另外起代码运行器 http://127.0.0.1:3001
```

The price movement monitor stores its DingTalk notification preference separately
from price monitoring. The monitor watches the Binance USDT perpetual crypto
directory.

The contract market-cap API starts with one bulk request to the Binance website's market
catalog and matches its circulating market caps to the USDⓈ-M contract
directory. For missing assets it shares the overview's CoinGecko and
CoinMarketCap sources, matching CoinMarketCap batch quotes by slug and
symbol. It then checks remaining assets in batches of individual requests.
Partial results refresh sooner to continue coverage.
If neither source provides a usable market cap, compatible contracts can
use an estimate from Binance's open-interest snapshot and circulating supply.
The token overview displays current circulating and maximum-supply market
caps once per asset.

Research shows the Binance long/short liquidation risk chart. The snapshot
API at GET /api/markets/liquidations?symbol=JCTUSDT returns price bands and
their openInterestShare and riskLevel. The chart grades modeled position
concentration if the mark price reaches each band. It exposes the price
bounds, direction, mark price and snapshot coverage. The API also retains
the modeled band notional fields for strategy calculations.

Live estimates allocate new positions across 1x, 2x,
3x, 4x, 5x, 7x, 10x, 20x, and 50x. They read the Binance public leverage
and margin schedule and use `binance-position-calibrated-2026-11-20`. A contract
with a maximum below 50x receives the 50x
weight at 20x. If its maximum is below 20x, all weight above that maximum
is assigned to the maximum.
The server fetches
the full public table in one request and caches validated schedules by symbol
for one hour. When a refresh fails or omits a symbol, its last validated
schedule can be used for up to 24 hours from its fetch time. A new estimate
requires a complete exchange schedule. Trigger prices use the maintenance rate and deduction
for the modeled account notional at the trigger. Representative entry
notionals are twice the first bracket cap, limited to 95% of the largest cap
permitted at that leverage.
The model prefers the longest complete 360-, 180-, 60-, or 30-day
CoinGecko daily circulating market-cap window and can use a complete 30- or
7-day Binance/CMC window as a fallback.
Contracts listed on Binance for less than 30 days can use available
post-listing daily samples. The cap bands have upper bounds of USD 30M,
200M, 1B, 4.5B, 15B, and 45B, with the last band starting at 45B. The factors
from lowest to highest are 0.4681, 0.6029, 0.7765, 1.0000, 1.2879, 1.6586,
and 2.1361. Without market cap history, BTCUSDT and ETHUSDT use the highest band
and other contracts use the neutral band (1.0000).

At each modelled opening, count five-minute mark-price candles in the previous
24 hours whose range (high minus low, divided by open) strictly exceeds each
of 0.5%, 1%, 2%, 4%, and 8%. Use the highest threshold exceeded by at least five
of the 288 completed candles. Levels 1 to 6 use factors of 1.0000, 0.6970,
0.4858, 0.3386, 0.2360, and 0.1645. The level falls as qualifying candles leave the
rolling window. Level 1 (1.00) applies if no threshold
qualifies or the window is incomplete. Once opened, each modeled cohort keeps
its leverage. The latest `leverageWeighting` describes newly opened positions.
The API exposes the market-cap, volatility, and combined factors, and the
panel shows the current long and short weights and effective margin rates.

The table gives the starting allocations at a combined factor of 1.

| Position side | 1x | 2x | 3x | 4x | 5x | 7x | 10x | 20x | 50x |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Long | 65.3934% | 20.9614% | 5.7870% | 3.2557% | 0.1497% | 0.0050% | 3.0976% | 0.7774% | 0.5728% |
| Short | 50.4771% | 40.1545% | 2.9852% | 5.8738% | 0.2741% | 0.0050% | 0.0050% | 0.0050% | 0.2202% |
| Effective margin at 0.5% maintenance | 100.00% | 64.85% | 43.18% | 32.35% | 20.00% | 14.29% | 10.00% | 3.65% | 1.55% |

Multiply the 5x, 7x, 10x, 20x, and 50x base weights by the product of the
market-cap and volatility factors. The remainder goes to 1x through 4x in
order, using 68.5483%, 21.9727%, 6.0662%, and 3.4128% for longs and
50.7355%, 40.3601%, 3.0005%, and 5.9039% for shorts.
Each allocation creates one modeled cohort for its side, entry and leverage.
For each leverage after fallback, derive an effective maintenance rate from the
Binance bracket rate minus its deduction divided by the representative notional.
The effective margin rate adds a calibrated multiple of the buffer between that
rate and `1 / leverage`. The multipliers for 1x through 4x, above 4x through 10x,
and above 10x are 1.30, 1.00, and 0.70. The 1x rate is capped at 100%.
The model multiplies entry price by the effective margin rate to get margin per
unit. Individual account balances, deposit timing, and fees are outside the inputs.
The reconstruction starts with no modeled positions. The first observed open
interest is the baseline for measuring changes; existing positions at that
point are not assigned entry or liquidation prices. The model adds positions
from later net increases and estimated turnover. Net increases use the
five-minute mark close as the entry proxy.
Nonpositive liquidation prices are excluded from price bands.
`positionAddScenario` assigns up to 20% of a positive open-interest change
per side to one-time adds to surviving cohorts. A cohort must have closed at
least halfway from its entry to its liquidation price. The added tranche uses
the same leverage and effective margin rate. The model assigns size only where
the combined liquidation price moves farther from the mark, with a cap of 25%
of each eligible cohort's surviving size. It deducts allocated size from the
same-side quantity available for new cohorts. This is an uncalibrated scenario.
The model removes levels crossed by the mark after formation and uses regular
contract candle volume to estimate position exits and replacements. After
accounting for the absolute net open-interest change, it assigns 50% of the
remaining volume equally to offsetting double opens and double closes. The
rest is single-side turnover.
For rising candles, 65% of single-side turnover is assigned to long exits
and 35% to short exits. Falling candles reverse those shares. Flat candles,
or candles without a verified open, use equal shares. Single-side turnover
uses the contract's five-minute volume-weighted average trade price for new
entries, computed as quote volume divided by base volume. It falls back to the
mark close if the average is unavailable. Net OI increases and replacements
from offsetting double opens use the mark close. For each side, offsetting
double closes and single-side turnover apply exponential retention to the
stock remaining after the net OI reduction, with mean open interest as the
rate denominator.
Cohorts crossed earlier in the candle are removed first. Their quantities
offset same-side net OI reductions, then offsetting double closes, then
single-side turnover. Net OI reductions exit profitable cohorts proportionally,
then other eligible and unidentified starting stock proportionally. Losing
positions whose mark close moves at least halfway toward
their liquidation trigger are used last for net reductions.
For each side, the remaining exit quantity from offsetting double closes and
turnover is split in a 60/30/9/1 ratio. The 60% share favors smaller absolute
moves from entry, with
greater distance from the liquidation trigger as a tie-breaker. The 30% share
uses unidentified starting stock first, then the earliest opening times among
cohorts eligible for the main allocation. Equal opening times favor greater
distance from liquidation. The 9% share goes to the positions with the highest
positive returns first. The 60% and 9% allocations use a reference price that blends
mark close and trade VWAP by the respective remaining double-close and turnover
exit quantities. The 1% share is allocated proportionally across near-liquidation
losing positions. Unfilled 30%, 9%, and 1% shares go to the 60% allocation. If
that allocation exhausts eligible modeled positions, it uses unidentified starting stock and
then remaining near-liquidation positions proportionally. These exits retain the
trigger and collateral of surviving positions. `positionExitScenario` records
these model parameters in live and replay responses.
Gross turnover can exceed endpoint open interest because a position can change
hands repeatedly. Estimated surviving new exposure enters the model at the
next candle boundary. If reported volume is below the absolute net open-interest change, the
model uses only the net open-interest update.
Each band is 1% of the current mark price. Divide the sum of its modeled
position quantities by the latest open interest on the same side. Shares
of at least 6% are extreme risk, 3% to below 6% are high risk, 0.25% to below
3% are elevated, and other occupied bands are low risk. The chart refreshes about once a
minute. Every high- and extreme-risk band can be selected in the list, which shows up
to three entries per side at a time and scrolls for the rest.
The grades express modeled exposure conditional on price reaching the band.
The coverage field divides each side’s charted quantity by the same open
interest, showing the nonnegative remainder as unassigned.

The live estimate requires a full 24-hour window of five-minute open interest,
mark candles, and contract volume. For contracts listed within that window,
it starts at the first published open-interest point after listing. Missing
data inside the required range causes the estimate to fail. Earlier mark
candles supply volatility inputs for the positions opened near the start.

Opening a contract’s risk chart also subscribes to Binance USDⓈ-M Futures
at `/market/ws/<symbol>@forceOrder`. The panel sums completed orders with
positive filled quantity by exchange trade time in five-minute windows.
A SELL is a long liquidation, and a BUY is a short liquidation. Each
reported amount is average fill price times cumulative filled quantity.

The model uses the latest snapshot received by the window's opening time,
with market data no more than three minutes old. After the mark candle
closes, its low triggers long positions and its high triggers short
positions. The model sums each reached position's quantity times its
liquidation price. The table shows both sides, their total, the difference
from Binance, and the relative error where the reported amount is positive.
The public stream is sampled. The table labels partial coverage and
withholds differences when a window lacks a prior snapshot or continuous
stream coverage. Each visit starts a new in-memory session with up to 48
closed windows. A closed connection retries automatically.

The earlier `binance-swolecharts-2026-11-19` profile used tiers up to 100x.
Its calibration fitted 47 contracts using the seven days
ending November 12 at 11:00 UTC. The following seven days were held out.
On 82 contracts with comparable observations, the median absolute percentage
error of the seven-day total fell from 85.5% to 64.0%. The new estimate was
closer for 65 contracts. The pooled total moved from 3.0% below the reference
to 12.7% above it. For the 35 contracts excluded from training, the median
error fell from 86.0% to 67.6%. Weight normalization and leverage ceilings
were verified for the 764 active Binance USDT perpetuals. The SwoleCharts
market directory matched 521 of those contracts at capture time.
[SwoleCharts API documentation](https://swolecharts.com/developers)

The seven-day amount figures above apply to that earlier profile. An earlier
alert score was fitted on the first four days of the November 12–19 replay
using five contracts. On the last three days across six contracts, including
BTC, mean average precision by contract, direction and day rose from 16.8%
to 20.9%. Using the same conservative price confirmation, the previous score
confirmed zero alerts and the fitted score confirmed 29, of which 24 fell
in a Swolecharts event interval. This covered 24 of 891 recorded event intervals.

Token details read supply limits, locked balances, and release records from
`lib/coin-unlock-snapshot.json`. The importer matches sources to perpetual
contracts using CoinGecko's contract identities. It combines CoinMarketCap
with reviewed project data, including Binance Research supply figures and
reviewed public schedules for INIT, ARB, and AGT. Binance's spot unlock calendar republishes
CoinMarketCap data, so it counts as the same source.
Verified mappings in `lib/coin-source-aliases.json` link CoinGecko IDs to their
CoinMarketCap slugs when they differ, such as `lombard-protocol` and `lombard`
for BARD. After updating the mappings, existing incomplete cache entries are
eligible for a fresh lookup immediately.
The API's `tokenomics` field includes up to three future releases, their
allocation breakdowns and supply percentages, and explicit coverage states.
If those releases contain no cliff unlock, `nextCliff` exposes the next
available cliff separately. `recentUnlocks` lists up to two past releases
in reverse chronological order, with the same allocation and percentage fields.
The page shows their allocation details and valuations at the current price.
Percentages use maximum supply where available, otherwise the snapshot's
total supply. Events derived from cumulative vesting curves carry
`timeKind: "interval-estimate"` and `periodStart`, so consumers can distinguish
release intervals from dated scheduled events. Completed intervals are dated
by their end time. Past scheduled events reflect source schedules. The page shows
the import time and keeps recent releases from earlier snapshots.
It reads the bundled snapshot and
the per-contract files in `.cache/unlocks/` before requesting schedules.
Missing coverage, expired events, and incomplete allocations trigger a lookup
for that contract only. Complete records are also rechecked after 24 hours.
Mixed cliff and linear totals are split only when the provider's allocation
amounts account for the entire event. A locked amount above its supply basis
is displayed as unverified.
Successful and partial results are written atomically. If a source still
lacks information or is unavailable, the app keeps the saved data and waits
six hours before trying again. Live market prices use their own cache.

Bitcoin uses the protocol parameters in `lib/coin-issuance-rules.json` and a
saved Blockstream height to calculate block subsidy, estimated daily issuance,
and the next halving height and estimated date. These are issuance estimates,
not a fixed daily vesting schedule. Total market cap is estimated as current
price multiplied by maximum supply. Explicitly unlimited supply is labeled
unlimited; unknown supply limits remain unknown.
ETH's separately configured staking rules describe validator issuance and
base-fee burning, with no fixed halving schedule. Its variable daily issuance,
burn, and net issuance stay null until a verified daily snapshot is supplied.

Set `DEFILLAMA_API_KEY` (API plan) and/or `TOKENOMIST_API_KEY` (a plan with
future unlock coverage) to import live cliff unlocks from either provider.
Each source can fail independently. The importer compares dates by UTC day
and release type, prefers an amount supported by more providers within 1%,
and otherwise prefers DefiLlama, then Tokenomist, then CoinMarketCap.
The event details show the other amounts when comparable. Linear estimates
and cliff events use different release definitions and are never added
together. Reviewed public records apply only to the listed tokens.

To refresh the snapshot manually, run `node scripts/refresh-unlock-snapshot.mjs`
from `docs/playground` with curl available. If your network needs a proxy, set
`HTTPS_PROXY` in the shell first. Refresh after a displayed event passes to
import later events and update locked balances and the Bitcoin height.
The importer replaces the file after downloading and matching token details,
preserving previously saved records for individual sources that fail.
Restart the server if it does not pick up the new file.
Use `--missing-only` to fill missing token records or
`--contracts=BTCUSDT,SUIUSDT` to refresh selected contracts while preserving
the rest of the snapshot. Cross-source slug aliases live in
`lib/coin-source-aliases.json` and still require matching token symbols.

The token-details panel can fetch the largest 200 on-chain holder addresses
on demand. Each address's share and the combined share use the same total
market cap as the token details. The current price cancels out, so the share
is the holder's token balance divided by maximum supply. For coins with
unlimited supply, shares use circulating market cap and the panel labels
that basis. Coins whose supply limit is unknown still show balances.
Results identify the chain and
contract, since a single-chain address list is not a global holder census.
Exchange, custody, vesting, burn, and contract addresses remain included.
Unsupported chains and incomplete rankings are labeled explicitly.
Contract addresses can come from either verified CoinMarketCap or CoinGecko
metadata. A supported primary contract is preferred when CoinGecko identifies
one. An alternate verified chain can provide a single-chain snapshot when the
preferred source is unavailable. Blockscout also covers Polygon and Gnosis.
Successful snapshots are cached for six hours in memory and in the ignored
`.cache/holders/` directory. Native ETH uses Ethereum's address list.
XRP uses XRPSCAN's nightly list with balances including escrow. TRX uses
TRONSCAN's top accounts with total balances including staked/unstaking amounts.
BNB Smart Chain tokens use Binplorer's exact base-unit balances. The public
endpoint covers up to 100 holders and the panel labels that result as partial.
Set the server-side `BINPLORER_API_KEY` to a Binplorer personal key to request 200.
BTC uses CoinLore's free top-100 page, explicitly labeled as partial and
approximate because the displayed balances are rounded. The BTC snapshot
uses the same six-hour cache. Other native chains without a verified source
show a coverage message.

The perpetual market details show the latest settled funding rate, the
exchange's estimate for the upcoming settlement, and up to 12 previous
settlements. Strategies can reuse `getMarketFundingRates(pair)` or call
`GET /api/markets/funding-rates?exchange=binance&symbol=BTCUSDT`.
OKX uses its instrument ID, such as `BTC-USDT-SWAP`. `previous` is the first
entry in newest-first `history`. `next` is the upcoming estimate. Each
entry has a decimal `rate` (0.0001 means 0.01%) and millisecond `time`.
The server shares snapshots by exchange and contract for up to 30 seconds.

Perpetual order-book snapshots are available through
`GET /api/markets/order-book?exchange=binance&symbol=BTCUSDT`
or the corresponding OKX instrument ID. Price levels contain a USDT price
and base-asset quantity, including converted OKX contract quantities.
The market page refreshes depth about every five seconds, requesting up to
1,000 levels per side from Binance and 5,000 from OKX. The table shows the
first 1,000 levels per side in ten groups of 100 with each group's price
range and quoted notional.

The app refreshes the lists every 15 seconds and also reacts to Binance
futures `!contractInfo` notifications. Futures and spot show taker buy
and sell turnover. Alpha shows total turnover because its public trade
direction field is deprecated. The 5-second, 30-second, and 1-minute
windows refresh every second from live trades. The 5-minute, 1-hour,
24-hour, and 7-day windows refresh after each closed minute.
OKX shows taker buy and sell turnover from live trades for short windows.
Until live trades cover a full minute, the one-minute row shows the last
closed candle's quote turnover. Longer perpetual windows use OKX's completed
contract taker-volume periods and show each window's cutoff. Longer spot
windows fill in as the live stream covers each full window. Confirmed candle
totals are available while directional data is missing.

The perpetual turnover panel shows the selected exchange's volume multiple to
two decimal places. It divides the most recent completed UTC day's quote volume
by the mean of up to 180 preceding full trading days. The server caches a valid
multiple until the next UTC day.

Use the price monitor embedded in the market page to watch all listed Binance
USDT perpetual contracts. **异动监控策略** and **告警记录** start collapsed on
each page load. Monitoring starts off by default.
Confirm the prompt after switching the strategy on or off. Turning it off
closes the price stream and cancels pending checks.
In local mode, turn on **异动监控策略 → 启用策略** to activate the Rust monitor.
It keeps monitoring after the browser closes, for as long as the launcher
is running. To run the saved rule independently of the web app, use
`start-playground.cmd monitor` or `npm run monitor`. On the public
Playground, keep the market page open for browser-based monitoring.
Set the window in whole seconds (10 to 300, default 30)
and enable upward alerts, downward alerts, or both, with separate thresholds.
Both thresholds range from 2% through 100%, inclusive. Previously saved
thresholds and windows outside their bounds are adjusted when the settings
are read.
Each direction maintains its own rolling samples and alert levels.
Changing the price thresholds or window restarts sampling. Existing signed
threshold settings migrate to the corresponding direction.
The local monitor uses the exchange's event timestamps. In browser mode, the
monitor samples the latest received price once per second. A rule triggers
when its signed percentage threshold is reached or exceeded.
Levels compound from the threshold price rather than the traded price.
For example, a 5% upward rule starting at 100 has levels at 105, 110.25,
and 115.7625. A sample can reach several levels and reports the highest one.
Each level reached starts a fresh window for the next level. If the window
expires, the monitor returns to looking for the start of a new series.

Price triggers appear in **告警记录**. The first trigger in each series
enters the turnover check queue. The configured window's Binance USDT
turnover must reach the configured multiple (2× through 100×, default 3×) of the baseline
before any alert in that series is issued. Later levels share that check.
Previously saved multiples outside this range are adjusted when read.
The form sets out-of-range numeric thresholds and turnover multiples to the
nearest limit when leaving the field or saving the settings.
If the price advances while the check is pending, the highest level reached
is reported when the check passes. The baseline
is the median quote turnover of 60 complete one-minute candles before the
window starts, scaled to its duration. The page shows the latest 100 price
triggers and their check results, including queued, unsuccessful, and
interrupted checks. In **告警记录**, check individual rows or use **全选** in
the table header to select all currently displayed rows. Choose **删除选中记录**
to remove them from the table. In local monitor mode, older retained records
fill the available slots. Browser mode keeps up to 100 triggers locally.
The daily change compares the trigger price with the
opening price of that Beijing calendar day. Confirmed alerts can also be
sent to a DingTalk group robot.

Before confirming an alert, the monitor forecasts **上涨** or **下跌** from
the move between the trigger price and the latest monitored sample.
If that price is unchanged or a newer sample is unavailable, it uses
the alert's own direction. The forecast appears in the DingTalk message.
The local monitor saves it with the alert even
when the page is closed. Older alerts without a saved forecast use
the direction recorded at the trigger.

Both **告警记录** and the DingTalk message show the turnover multiple and
the baseline-to-window turnover in units of 10,000 USDT, for example
`成交额3.25倍(12万 -> 39万)`. Upgrades show the turnover comparison from
the first checked window of the same series.

On Windows, launch with `start-playground.cmd` and open **交易策略 → 钉钉推送**
on the local market page. Paste the group robot Webhook and, if signing is
enabled, its signing secret. Click **保存并启用**, then **发送测试消息** to check
delivery. On the local settings page, enter up to 500 characters of custom text
or leave the test message field blank to send the default. Then click
**异动监控策略 → 开启钉钉通知** to send confirmed alerts
from the monitor. Notifications start off by default.
**停止钉钉通知** stops sending while alerts continue to appear on the page.
Use **暂停推送** or **恢复推送** for the server-wide robot setting.
Existing `DINGTALK_WEBHOOK_URL` and
`DINGTALK_WEBHOOK_SECRET` values act as a fallback until a robot is saved on
the local page. To enable editing when starting the server manually, set `PLAYGROUND_LOCAL_SETTINGS=1`
and bind Next.js to `127.0.0.1`. Browser requests to send notifications
also require local settings mode.
Templates, delivery, and Webhook signing are implemented in the Rust service.
The browser submits typed events using `lib/strategy-notification-events.ts`.

The local monitor stores its rule, price triggers, alerts and latest DingTalk
delivery attempts in `.cache/market-monitor/monitor.sqlite`. Both processes
use the same `PLAYGROUND_MONITOR_DB` override if set. An existing local
monitor rule takes precedence. The first local rule can reuse thresholds
and notification preferences previously saved by that browser.
The monitor starts a new price window after reconnecting, re-enabling, or
changing the rule.
Alerts include the level and Binance's latest available five-minute
all-account long/short ratio and top-trader position ratio at the trigger time.

Failed or rate-limited deliveries retry at most twice. The worker retains 30 days
of history on disk. With Node.js 24, `node --run monitor` from
`docs/playground` also starts the worker in the foreground for diagnostics.

### 下单执行与测试策略

策略不直接调用交易所。策略只产出一个 `OrderIntent`（下单意图：合约、方向、
USDT 金额、杠杆、止损 %、止盈 %、最长持仓时间），交给
`market-service/src/trading.rs` 里的统一执行层处理：

1. 检查风控上限，设置杠杆，用**带价格保护的限价 IOC 单**开仓（见下面「执行加固」）。
2. 立刻在币安挂好止损和止盈条件单（按标记价格触发），并回读核对。这样即使本服务停止，
   交易所仍可执行保护单。止损单没挂上，服务会立即平掉这笔；止盈单没挂上只提醒。
3. 每 5 秒检查一次进行中的交易：
   - 开仓结果未知的，按订单号核对结局；
   - 交易所里的仓位没了，说明止损或止盈触发了，系统会撤掉另一张条件单；
   - 超过最长持仓时间的交易，会用限价 IOC 平仓，限价内没平完就按新报价继续平。

#### 执行加固（2026-12，参考 arb-bot 的执行层）

- **没有无上限的市价单**：开仓、平仓都是限价 IOC，买价不超过卖一 ×(1 + 滑点上限)，卖价不低于买一 ×(1 − 滑点上限)，
  滑点上限默认 1%（`PLAYGROUND_MAX_SLIPPAGE_PERCENT`，0.05 ~ 5）。限价内成交多少算多少，按实际数量挂止损止盈；
  一点没成交记为「未成交」，不算失败。
- **区分「被拒」和「结果未知」**：订单号先写进交易记录再发单。超时、断线、5xx 这类结果未知的不当成失败、不重发，
  交易停在「待核对」，后台按订单号查回结局（15 秒后还查不到才认定交易所没收到）。
- **认定「没成交」前要有确凿证据**：币安的下单回应（`newOrderRespType=RESULT`）常常只有成交数量，没有成交额和均价
  （2026-12-02 模拟盘实测踩到：一笔已成交的单被当成「未成交」，留下了没有止损的仓位）。现在只有交易所明确说成交数量为 0
  才算没成交；有数量没金额就按订单号查完整结果；认定没成交之前还会再看一眼交易所持仓，有持仓就按成交处理并挂上保护单。
- **对账不占交易台**：对账只读，不再占交易台的锁，免得每分钟让下单碰上「正忙」。
- **下单后回读核对**：币安会悄悄忽略不认识的参数，所以开仓单核对类型、有效方式、方向和限价，
  止损止盈单核对类型、方向、持仓方向和触发价；不符的条件单撤掉，当成没挂上。
- **先预览、再确认**：`POST /api/trading/preview` 走完和下单相同的全部检查，现拉盘口给出计划
  （数量、最优价、预估成交均价和滑点、限价、保证金、止损止盈价），不下单、不改任何设置。实盘下单要手输币种名确认；
  页面下单出错会锁住按钮，先核对，点「再下一笔」才解锁。
- **补全的检查**（每条拒绝都写明是哪条规则拦的）：盘口深度（价格保护以内要能成交整笔）、可用保证金
  （所需保证金 × 1.1）、盘口数据超过 5 秒没更新、对账太旧时开仓前现对一次。
- **对账更严**：持仓对不上（止损单缺失、数量不符、有不是策略开的持仓）都会暂停开新仓；止盈单缺失、多余挂单只提醒。
- **熔断**：连续 3 笔异常（开仓结果未知、止损没挂上被迫平仓）自动暂停开新仓并通知；没成交、开仓前被拒的不算。
- **执行报告**：每笔记下下单前的最优价、预估均价和限价，对比实际成交均价，算出滑点和耗时，「下单记录」开仓价旁显示滑点。
- **交易台不排队**：已有下单、平仓或后台检查在跑时，最多等 3 秒，还没轮到就返回 409「交易台正忙」。
  下单、平仓、一键全平在独立任务里执行，浏览器关掉也不会把「开仓 → 挂止损」劈成两半。
- **记录只隐藏、不删除**：「删除」下单记录只是隐藏，每日亏损上限、冷却和统计照样算进去
  （以前删掉当天亏损的记录就能绕过每日亏损上限）。
- **失败时偏安全**：暂停开仓的状态文件读不出来时按「已暂停」处理；同一份数据只允许一个服务实例运行（`monitor.lock`），
  防止两个实例用同一个账号重复下单；收到停止信号后不再接受新的下单和平仓，等进行中的做完（最多 120 秒）再退出。
- **钉钉**：同一编号的消息 30 分钟内只发一次（例如同一笔「平仓未完成」），发送前把 32 位以上的十六进制串抹掉。

策略通过统一执行层下单后，订单显示在 **持仓** 页的交易记录中（旧页面叫「下单记录」）。当前由测试策略下单，
异动监控策略仅记录告警。当前账户进行中的交易可使用 **限价平仓** 按钮。
在 **下单记录** 可搜索交易对、按状态和账户筛选，结果每页显示 10 条。
点击 **详情** 可查看策略、止损止盈、开仓和平仓手续费及订单明细。
可勾选单条记录，或跨页全选符合筛选条件的已结束记录后隐藏。更改筛选条件会清除勾选。
进行中的记录不能隐藏。隐藏只是不显示，每日亏损和统计照样计入。
下单记录按币安返回的实际成交数量和成交额显示开、平仓均价及净盈亏。
两侧手续费分别按普通用户 Taker 费率 0.05% 估算，净盈亏不计资金费。
止损止盈触发后按实际订单查询成交，缺少可核实成交数据时显示空值。

本机页面的 **交易策略 → 账号设置** 集中配置钉钉机器人和币安账户。
币安账户只提供模拟盘和实盘登录。登录时核对 API Key 和双向持仓设置；
已登录时须先登出才能登录其他账号。有进行中的策略交易时须先结束交易才能登出。
凭据以本机 JSON 文件保存，默认路径为 `.cache/market-monitor/monitor.binance-account.json`
（相对于 `docs/playground`），自定义数据库时会随数据库路径变化。页面不回读凭据。
文件内容未加密，Unix 下新文件权限为 `0600`，Windows 使用目录的文件访问权限。
登出会用无凭据的状态替换该文件。仅当该文件不存在时使用以下环境变量作为后备配置：

| 取值 | 含义 | 需要的环境变量 |
| --- | --- | --- |
| `off`（默认） | 不下单 | 无 |
| `demo` | 币安模拟盘 Demo Trading（`demo-fapi.binance.com`） | `BINANCE_DEMO_API_KEY`、`BINANCE_DEMO_API_SECRET`（在 demo.binance.com 创建） |
| `live` | 币安实盘 | `BINANCE_API_KEY`、`BINANCE_API_SECRET`，以及 `PLAYGROUND_LIVE_TRADING_CONFIRM=YES_I_UNDERSTAND_REAL_MONEY` |

默认风控上限：单笔金额模拟盘 200 USDT、实盘 20 USDT，同时最多 3 笔交易，
杠杆不超过 5 倍，每日亏损上限模拟盘 100 USDT、实盘 10 USDT，开仓前切换为逐仓，同一个币平仓后冷却 30 分钟（见下方「交易保护」），可在 `.env.example` 中查看并修改。止损幅度必须小于约
`80% × 1 / 杠杆`，确保止损在强平之前触发。其他限制：

- 币安 USDⓈ-M 账户的持仓模式须为双向。旧单向策略仓位继续按原模式管理；
- 同一个合约允许同时管理一个多仓和一个空仓。两侧共用杠杆；
- 同方向已有策略交易、交易所仓位或未成交订单时，拒绝该方向的新单；
- 只能在本地模式（`start-rust-markets.mjs` 启动）下单，和后台监控使用同一个服务器令牌保护。

**交易策略 → 测试策略** 用来验证整条下单链路。选择合约、做多或做空，
填写金额、杠杆、止损、止盈和持仓分钟数。

新增策略时参照 `market-service/src/test_strategy.rs`：读取行情或调研指标 →
返回一个 `OrderIntent` → 调用 `Trader::submit`。

#### 交易保护

工作台 **设置 → 交易保护** 在连接币安账号后显示，对所有策略生效（所有开仓都经过 `Trader::submit`）：

- **每日亏损上限**：北京时间当天平仓的交易合计亏损达到上限，就暂停开新仓，第二天 0 点自动恢复。
  默认模拟盘 100 USDT、实盘 10 USDT，可用 `PLAYGROUND_DAILY_LOSS_LIMIT` 修改。
  盈亏按实际成交计算，手续费按普通用户 Taker 费率 0.05% 估算；成交记录不完整时按开平仓价估算，
  只知道开了仓时按触发止损估算（偏保守）。已有持仓不受影响，仍由交易所的止损止盈单保护。
- **一键全平**：撤掉止损止盈单，市价平掉当前账户所有进行中的策略交易，并暂停所有策略开新仓，
  点 **恢复开仓** 后才解除。暂停状态保存在 `monitor.trading-guard.json`，服务重启后仍然有效。
  不是策略开的持仓（手动下的单）不会动，会在对账结果里列出来。
- **逐仓**：开仓前把合约切换为逐仓，每笔交易的亏损只限于自己的保证金，不会连累整个账户。
  已经是逐仓时直接下单；这个币已有全仓持仓或挂单、无法切换时拒绝开仓。设置 `PLAYGROUND_MARGIN_MODE=cross` 可关闭。
- **单币冷却**：同一个币的交易平仓后，默认 30 分钟内任何策略都不能再开这个币，避免同一波行情里反复进出。
  用 `PLAYGROUND_SYMBOL_COOLDOWN_MINUTES` 修改，0 表示不冷却。
- **钉钉交易通知**：开仓、平仓（包括止损止盈在交易所触发）、开仓失败、平仓失败都会推送，内容包括账户、策略、
  方向、金额、价格和估算盈亏；在后台发送，不会拖慢下单。需要在「消息通知」中配置钉钉。
- **对账**：每分钟比对一次本地进行中的交易和币安账户里的持仓、普通挂单和条件单（algo order）：
  - 有持仓但找不到止损单：**严重**，暂停开新仓，直到止损单恢复或仓位平掉；
  - 找不到止盈单、持仓数量和记录相差超过 1%、有不是策略开的持仓或挂单：提醒；
  - 刚开仓 30 秒内还在挂保护单，不对账。
  新出现的问题会发到钉钉（需要在「消息通知」中配置），同一个问题解决之前只提醒一次。

改动的文件：`market-service/src/trading/guard.rs`（新增，规则和测试）、`trading.rs`、`store.rs`、
`notifications.rs`、`routes.rs`（`POST /api/trading/close-all`、`POST /api/trading/resume`），
`app/markets/trading-guard.tsx`（新增）、`use-trading.ts`、`market-monitor.tsx`、`lib/trading-types.ts`、
`lib/trading-request.ts`、`lib/market-service-proxy.ts`、`app/api/trading/{close-all,resume}/`。

#### 本次改动的文件

整体链路：页面 → Next.js 转发（带服务器令牌）→ Rust 服务 → 统一执行层 → 币安。

**Rust 后端（`market-service/src/`）**

| 文件 | 改动 | 作用 |
| --- | --- | --- |
| `trading.rs` | 新增 | 统一执行与风控。读取账户模式和风控上限；`OrderIntent` 下单意图；`Trader::submit` 负责风控检查 → 设杠杆 → 市价开仓 → 挂止损/止盈条件单；`Trader::check` 每 5 秒检查触发和到期；`Trader::close` 手动平仓。使用单独的交易客户端，不和行情请求抢同一把锁 |
| `test_strategy.rs` | 新增 | 把交易表单中的做多、做空和交易参数转成 `OrderIntent` |
| `store.sql` | 修改 | 新增 `trade` 表，保存每笔交易及其全部订单（JSON） |
| `store.rs` | 修改 | 新增 `save_trade`、`active_trades`、`trade`、`recent_trades` |
| `routes.rs` | 修改 | 交易状态、账号设置、测试下单和平仓接口都需要服务器令牌 |
| `main.rs` | 修改 | 启动时创建 `Trader`，打印下单模式，后台运行检查循环 |

**前端（Next.js）**

| 文件 | 改动 | 作用 |
| --- | --- | --- |
| `app/api/trading/route.ts`、`test-order/route.ts`、`close/route.ts` | 新增 | 转发到 Rust 服务；只接受本地模式、同源、JSON 请求 |
| `lib/trading-request.ts` | 新增 | 下单和平仓请求的公共检查与转发 |
| `lib/trading-types.ts` | 新增 | 交易、订单、账户状态的类型定义，以及盈亏估算 |
| `lib/market-service-proxy.ts` | 修改 | 下单相关路由加入需要令牌的白名单 |
| `app/markets/use-trading.ts` | 新增 | 每 4 秒读取下单状态；提供下单、平仓方法 |
| `app/markets/test-strategy.tsx` | 新增 | 「测试策略」面板：账户模式标签、余额、风控上限、下单表单和二次确认 |
| `app/markets/trade-records.tsx` | 新增 | 「下单记录」表格：状态、止损止盈、订单明细、盈亏、市价平仓按钮 |
| `app/markets/binance-settings.tsx` | 新增 | 在本机账号设置中连接模拟盘或实盘 |
| `app/markets/market-monitor.tsx` | 修改 | 交易策略区域挂上测试策略面板和下单记录 |
| `app/markets/markets.module.css` | 修改 | 模拟盘/实盘标签、下拉框、平仓按钮样式 |

**配置与文档**：`.env.example` 增加下单相关环境变量说明；本 README 增加本节。

#### 运行环境

- Node.js 24（项目使用 `URL.parse` 等新接口，Node 20 下下单请求会失败）。用 nvm 时先执行 `nvm use 24`。
- Rust stable。macOS 用 Homebrew 安装 rustup 后，需要把 `/opt/homebrew/opt/rustup/bin` 加入 `PATH`。
- 首次启动会自动编译 Rust 服务，之后启动只需几秒。

#### 配置模拟盘

1. 登录 [demo.binance.com](https://demo.binance.com)，在 API 管理中创建模拟盘 API Key。模拟盘 Key 和实盘 Key 是分开的。
2. 在模拟盘 USDⓈ-M 合约设置里，把「持仓模式」设为 **双向持仓**。
3. 启动（Windows 可直接运行仓库根目录的 `start-playground.cmd`）：

   ```bash
   cd docs/playground
   nvm use 24
   export PATH=/opt/homebrew/opt/rustup/bin:$PATH
   node scripts/start-rust-markets.mjs
   ```

4. 在本机 **交易策略 → 账号设置 → 币安账号** 选择「模拟盘」，填 Key 和 Secret 后点击 **登录**。

#### 测试方法

**第 1 步：离线测试（不需要 API Key）**

在仓库根目录执行：

```bash
(cd docs/playground/market-service && cargo test --locked)   # Rust 单元测试
(cd docs/playground && npx tsc --noEmit -p .)                 # 前端类型检查
```

`trading.rs` 中的测试覆盖：未配置模式或 Key 时不下单；实盘必须设置确认变量，且不能使用模拟盘 Key；
模拟盘客户端的请求地址指向 `demo-fapi.binance.com`；止损幅度超过强平距离、金额超过上限时拒绝下单；
交易记录能正确写入和读出数据库。

**第 2 步：检查连接（只读，不下单）**

浏览器打开 <http://127.0.0.1:3000/#settings>，看 **币安账号** 和 **测试下单** 两块：

- 顶部显示橙色「模拟盘」标签和「可用 xxx USDT」，说明 Key 有效、连接的是模拟盘；
- 显示「余额读取失败：API-key format invalid（-2014）」等错误，说明 Key 填错或不是模拟盘 Key。

（`/api/trading` 等本机接口要带本机令牌，令牌嵌在页面里；直接看页面最方便。）

**第 3 步：模拟盘端到端测试**

选择做多或做空，填好金额、杠杆和保护参数，点 **预览**：后端走完全部检查、现拉盘口给出计划（数量、限价、预估成交价、保证金）。
核对后点 **确认下单**（实盘要手输币种名）。然后到 **持仓** 页的持仓卡和交易记录（点「详情」看订单）逐项核对：

| 测试项 | 操作 | 页面上应看到 | 币安模拟盘上应看到 |
| --- | --- | --- | --- |
| 开仓 + 挂保护单 | 预览后确认下单 | 状态「持仓中」；订单：开仓·已成交、止损·已挂单、止盈·已挂单 | 「仓位」中有该合约；「条件单」中有两张止盈止损单 |
| 手动平仓 | 持仓卡上点「平仓…」，核对预览后确认 | 状态「已平仓 · 手动平仓」；止损、止盈·已撤销；平仓·已成交 | 仓位和条件单都消失 |
| 止损或止盈触发 | 把止损、止盈都改为 `0.2%` 再运行，等待价格波动 | 「已平仓 · 止损触发」或「止盈触发」，另一张条件单「已撤销」 | 仓位消失，条件单清空 |
| 持仓到期 | 持仓时间填 `1` 分钟，止损止盈填大一些（如 5%） | 约 1 分钟后「已平仓 · 持仓到期，市价平仓」 | 仓位和条件单都消失 |

触发检查每 5 秒运行一次，页面每 4 秒刷新一次，状态变化最多延迟约 10 秒。

**第 4 步：异常场景（都应拒绝下单，并显示中文原因）**

| 场景 | 预期提示 |
| --- | --- |
| 金额超过单笔上限（如 5000） | 下单金额超过单笔上限 |
| 交易对不存在（如 `NOPEUSDT`） | 不是可交易的币安 USDT 永续合约 |
| 5 倍杠杆、止损填 20% | 止损幅度必须小于 16.00%，否则可能先被强平 |
| 同一合约同方向已有进行中的交易 | 已有同方向的策略交易，本次不下单 |
| 币安上已有同方向手动仓位 | 在交易所已有同方向持仓，本次不下单 |
| 账户为单向持仓模式 | 请在币安 USDⓈ-M 合约设置中启用双向持仓 |
| 金额太小（低于交易所最小下单额） | 低于最小下单数量 / 最小下单金额 |

**第 5 步：服务重启恢复**

在持仓中时按 `Ctrl+C` 停止服务，再重新启动：止损止盈单仍挂在交易所，仓位不受影响；
重启后检查循环会接着管理这笔交易（检测触发、到期平仓）。

#### 常见错误

| 错误 | 原因与处理 |
| --- | --- |
| `API-key format invalid（-2014）` | Key 格式不对或填错，检查是否多复制了空格 |
| `Invalid API-key, IP, or permissions（-2015）` | Key 没有合约权限、IP 不在白名单，或把实盘 Key 用在了模拟盘（反之亦然） |
| `Margin is insufficient（-2019）` | 保证金不足，降低金额或提高杠杆 |
| `Rust 行情服务暂时不可用` | Rust 服务没启动或已退出，查看启动终端的报错 |
| 页面显示「仅本地模式可用」 | 没有用 `start-rust-markets.mjs` 启动，或不是通过 `127.0.0.1` / `localhost` 访问 |

#### 切换到实盘前

1. 先在模拟盘完成上面第 3、4 步的全部测试。
2. 实盘 API Key 只开「合约交易」权限，**不要开提现**，并绑定 IP 白名单。
3. 在实盘 USDⓈ-M 账户启用双向持仓。在 Playground 的 **账号设置** 登出旧账户后选「实盘」，
   填实盘 Key 和 Secret，并勾选真实资金下单确认后登录。
4. 实盘单笔上限默认 20 USDT，建议先用最小金额测试。仓库规定实盘测试每笔不得超过 25 美元。
5. 页面显示红色「实盘」标签，下单确认弹窗会额外提示「实盘，真实资金」。

### 量化工作台

本机运行 `node scripts/start-rust-markets.mjs` 后打开 <http://127.0.0.1:3000>。页面由 Rust 服务直接下发
（`market-service/web/`：一个 HTML、一个 CSS、几个原生 JS 模块，编进二进制，不需要构建工具），只在本机模式下可用。
五个页签按「发现 → 规则 → 管理 → 复盘」组织：

- **异动**：监控状态和今天的数字；最近告警的体检卡，点开就地看这个币的走势、持仓量、爆仓、资金费率、盘口和基本面；
  实时雷达和全部异动记录折叠在下面。
- **策略**：异动规则和交易保护规则，保存前预估最近 24 小时会告警几次；启停监控、开关钉钉通知。
- **持仓**：账户、交易保护状态（暂停 / 恢复、对账、一键全平）、每笔持仓、累计盈亏曲线和交易记录；平仓先预览再确认。
- **复盘**：信号统计、告警影子记录（体检准不准）、成本校准、持币集中度和研究数据管理。
- **设置**：币安账号（模拟盘 / 实盘）、钉钉推送、测试下单和后台服务状态。

各页的细节和约定见下面「工作台的页面与约定」。本节之后到「工作台的页面与约定」之前的几节，是各功能加入时的记录：
功能本身都还在（搬进了新页面），但里面提到的 `app/workbench/`、`app/markets/`、`lib/*.ts` 等前端文件已在 2026-12 删除。

#### 实时雷达（异动监控中心）

后端 `market-service/src/radar.rs`，接口 `GET /api/monitor/radar`（需要本机令牌），页面每 30 秒刷新一次。
它和价格异动告警是分开的：不管告警规则开没开，只要程序在运行，雷达就在运行。**雷达只用来看盘，没有经过历史检验，不会自动下单。**

| 区块 | 内容 | 数据来源 |
|---|---|---|
| 数据来源 | 每个来源最近一次更新的时间；超过两个周期没更新标黄（延迟），推送断开标红（中断） | — |
| 市场温度 | 5 分钟、15 分钟、1 小时里涨跌超过自身正常波动 3 倍的合约数；BTC 涨跌；15 分钟强平总额；按成交额加权的平均资金费率；横盘增仓的合约数 | 下面各项 |
| 异动最强 | 按 15 分钟强度排序的前 10 个合约，显示三个窗口的涨跌幅和强度 | 行情推送 `!miniTicker@arr` |
| 强平聚集 | 15 分钟里多单、空单被强平的金额，以及占 24 小时成交额的比例 | 强平推送 `!forceOrder@arr` |
| 持仓量异动 | 按 15 分钟持仓量强度排序的前 10 个合约：持仓量变化和强度、同一段时间的价格变化、60 分钟振幅、持仓金额，符合条件的标「横盘增仓」 | `openInterestHist`（每 5 分钟） |
| 持仓量 × 价格四象限 | 价涨仓涨（新多头进场）、价涨仓跌（空头回补）、价跌仓涨（新空头进场）、价跌仓跌（多头离场），各列持仓量变化最大的 5 个 | 同上 |
| 资金费率极值 | 资金费率最高和最低的各 5 个，带结算周期和基差 | `premiumIndex`（每分钟）、`fundingInfo`（每 5 分钟） |
| 基差偏离最大 | 标记价相对指数价偏离最大的 10 个 | `premiumIndex` |
| 短结算周期 | 结算周期为 1–2 小时的合约（包括成交额不够门槛的） | `fundingInfo` |
| 事件与风险 | 安排下架的合约、7 天内上线的合约、记录下的事件 | `exchangeInfo`（每 10 分钟） |

- **统计范围**：数据始终收集正在交易的全部 USDT 加密永续合约（约 520 个，内存约 10 MB，不写硬盘）。页面右上角可以切换统计范围
  「全部 / ≥500 万 / ≥2000 万」（按 24 小时成交额，接口参数 `minTurnover`），默认全部。冷门币成交稀疏，强度容易偏高，需要时用范围过滤。
  「短结算周期」和「事件」不受范围限制。
- **强度**：涨跌幅 ÷（窗口开始前 24 小时 1 分钟收益率的 σ × √窗口分钟数），和信号统计的 zScore 是同一个算法、同一个函数（`signals.rs` 的 `return_sigma`）。
  启动时每个合约下载最近 1500 根 1 分钟K线（每秒一个请求，约每分钟 600 权重，币安限额每分钟 2400），全部合约约 9 分钟补齐，
  一次性下载约 80 MB，成交额大的先补；行情推送断开超过 5 分钟会重新下载。
- **持仓量**：用 `openInterestHist` 的 5 分钟数据，和存档、研究、币安公开数据仓库是同一个口径。第一次每个合约读最近 300 个点（25 小时），
  之后每 5 分钟（整点后 120 秒，币安要整点后一分半左右才出新点）只补最近 6 个。
  持仓量直接请求公开接口（不经过 ccxt 的共用连接），同时 4 个请求，全部合约约 1 分钟读完（一个一个读要 5 分钟以上，会赶不上下一轮）。
  全部合约每 5 分钟约 520 次请求，币安这个接口的限额是每个 IP 每 5 分钟 1000 次，和存档共用；被限流时停下这一轮，下一轮再读。
  有一部分合约的新点出得晚，一轮读完后过 60 秒把还没拿到最新整点数据的合约再读一次。
  持仓量强度 = 15 分钟持仓量变化 ÷（前 24 小时 5 分钟变化的 σ × √3），σ 和价格强度用同一个函数。价格变化和振幅按持仓量的时间点计算，所以比实时行情晚几分钟。
- **横盘增仓**（初始规则，没有经过历史检验）：60 分钟收盘价振幅 ≤ 1.5%，15 分钟持仓量增加 ≥ 2%，而且持仓量强度 ≥ 3 倍。
  规则写在 `market-service/src/detectors.rs`，以后做历史回测时直接用同一份规则。出现时记一条 `quietOiSurge` 事件，同一个合约 30 分钟内只记一次。
- **下架排期**：根据合约列表里的交割时间（`deliveryDate`）判断。永续合约默认是 2100 年，币安安排下架时一般会改成下架时间。
- **事件库**：结算周期变化、新上线、安排下架、横盘增仓写进本地数据库 `monitor.sqlite` 的 `radar_event` 表，同一事件只记一次，给以后的研究当样本。
  结算周期是和上一次读取相比，所以程序重启后的第一次读取只当作基准，不记事件；上线不到 2 天的合约不记结算周期变化。
- **强平会少算**：币安每个合约每秒只推最新一笔强平。
- 设置 `PLAYGROUND_RADAR=0` 可以关闭雷达。

改动的文件：`market-service/src/radar.rs`、`detectors.rs`（新增，含测试）、`main.rs`、`routes.rs`、`store.rs`、`store.sql`（新增 `radar_event` 表）、
`binance.rs`（新增 `fundingInfo` 接口）、`signals.rs`（σ 算法抽成 `return_sigma` 共用）、`monitor.rs`、`archive.rs`（复用行情和强平推送的解析）；
前端 `app/workbench/radar-panels.tsx`、`use-radar.ts`（新增）、`monitor-center.tsx`、`workbench.module.css`、`lib/radar.ts`（新增，含测试）、
`app/api/monitor/radar/`（新增）、`lib/market-service-proxy.ts`。

### 信号效果统计

在把异动监控策略接入自动下单之前，先用数据回答：**异动出现后马上追进去，扣除手续费和滑点后能不能赚钱，在什么条件下更容易赚钱？**
页面位置：**交易策略 → 信号效果统计**，仅本机模式可用。

#### 样本从哪来

| 来源 | 怎么得到 | 优点 | 缺点 |
|---|---|---|---|
| 历史扫描 | 读取成交额前 N 个合约最近若干天的 1 分钟K线，找出「窗口内涨跌超过阈值」的异动，在下一分钟开盘价进场 | 几分钟到十几分钟就能拿到几百上千个样本 | 只能用 1 分钟粒度近似实时策略的秒级窗口 |
| 实时告警 | 异动监控策略记录的异动（包括成交额不足、没有推送的），发生 1 小时后自动补算，按告警价进场 | 和实盘策略的信号完全一致；告警当分钟用逐笔成交还原价格路径 | 需要开启策略并长期运行才能积累样本 |

同一合约 30 分钟内只取一次历史样本，避免同一波行情被重复计算。扫描时每个请求间隔 0.65 秒，
约占币安单 IP 请求额度的一半，不影响页面行情；扫描 100 个合约 7 天大约需要 30 分钟，新的扫描会替换上次的结果。
扫描最长 365 天：K线和资金费率可以拉很多年，持仓量只有最近约 30 天，更早样本的持仓量变化留空。
页面最多展示最新的 10000 个样本，更早的样本仍保存在本地数据库里。

#### 每个样本记录什么

- **发生时的特征**：前 1 小时涨跌、BTC 同期涨跌、窗口内主动买入占比、15 / 60 分钟持仓量变化、
  最近一次资金费率、24 小时成交额、北京时间时段、成交额倍数。只用发生时已经存在的数据，不会“偷看未来”。
- **之后 4 小时的走势**：1、5、15、30、60、120、240 分钟后顺着异动方向的收益，以及第 1 小时内的最大浮盈和最大浮亏。
- **波动率**：前 24 小时 1 分钟收益率的标准差（σ），以及「波动率倍数」= 异动幅度 ÷（σ × √窗口分钟数），
  表示这次异动是这个币平时波动的几倍。扫描时可以额外要求波动率倍数不低于某个值。
- **出场方式模拟**（共 15 种）：
  - 固定止损止盈，最多持仓 60 分钟：1%/1%、1%/2%、1.5%/3%、2%/2%、2%/4%、3%/6%；
  - 最多持仓 5 分钟：1%/0.75%、1%/1%；
  - 最多持仓 4 小时：2%/4%、3%/6%；
  - 按波动率：止损 1.5σ / 止盈 3σ（60 分钟）、2σ / 4σ（4 小时），σ 为这个币前 24 小时的 1 小时波动幅度；
  - 保本止损：2%/4%，浮盈达到 2% 后止损移到开仓价（4 小时）；
  - 移动止损：不设止盈，止损跟随最好价格回撤 2% 或 3%（4 小时）。
  顺势追进去和反向操作各算一份。同一分钟内同时碰到止损和止盈时按止损计；开盘就跳过止损价时按开盘价成交，结果偏保守。

#### 怎么看结果

- 「出场方式模拟」表的 **追进去每笔平均** 是扣除成本后每笔的平均盈亏，为正才说明有优势。
  成本默认「按流动性分档」：当时 24 小时成交额 ≥5 亿每笔 0.14%，1–5 亿 0.2%，2000 万–1 亿 0.3%，
  更低或未知 0.5%（双边吃单手续费约 0.1% 加滑点）；也可以选固定的 0.1%–0.3%。
- 「分组对比」按某个特征把样本分组，例如只看 BTC 同向、持仓量增加、成交额倍数 ≥5 倍的异动，用来寻找入场过滤条件。
- **一次全市场大行情会同时产生几十个样本**，所以面板同时显示：
  - **独立事件数**：相隔 15 分钟以内的异动算同一事件，以及「盈利事件占比」；
  - **前半段 / 后半段**：样本按时间分成两半分别统计；
  - **行情类型**：按异动之前 5 分钟内有几个币也在异动，分为个币独立（≤3 个）、中间、全市场（≥10 个）。
    只数之前的币，和实盘时能看到的一致；
  - **相对 BTC 的超额涨跌**、**前 5 分钟顺向 / 反向爆仓金额**（只有存档接收期间的样本才有）。
- **前 24 小时振幅**：异动窗口开始前 24 小时完整 1 分钟K线的（最高价 − 最低价）÷ 最低价，缺一分钟就记为未知。
- 只有同时满足以下条件才标「可信」：每笔平均 ≥ +0.15%、前后两段都为正、总盈利 ÷ 总亏损 ≥ 1.2、
  去掉最赚的 2 笔后仍为正、独立事件 ≥ 50 个。
- 默认只看异动发生时 24 小时成交额 ≥ 2000 万的样本。扫描只包含现在仍在交易的合约，已下架的币不在其中。
- 样本数后标「少」表示样本不足 30 个或独立事件不足 25 个，偶然性很大，不要据此下结论。

#### 本地历史缓存与数据存档

两者都存在 `.cache/market-monitor/monitor.history.sqlite`，和监控数据库分开。

- **缓存**：历史扫描下载过的 1 分钟K线、5 分钟持仓量和资金费率会保存下来。再次扫描只下载缺的部分，
  缓存只差最近 15 分钟时直接使用。实测 10 个合约 2 天的扫描，第一次 53 秒，之后约 2 秒。
- **存档**（后台自动运行，`PLAYGROUND_ARCHIVE=0` 可关闭）：
  - 每 5 分钟保存全部合约的标记价、指数价和最新资金费率；
  - 实时接收强平推送。币安对每个合约每秒只推最新一条，行情激烈时会漏，只作定性参考；
  - 每 6 小时补拉每个合约最近的 5 分钟持仓量、大户持仓多空比和全市场账户多空比。
- 存档请求间隔 1.2 秒，比扫描慢，两者同时运行也在币安限额以内。

#### 改动的文件

| 文件 | 说明 |
|---|---|
| `market-service/src/signals.rs` | 新增：历史扫描、实时告警补算、特征和止损止盈模拟，样本存在 `signal_sample` 表 |
| `market-service/src/history.rs` | 新增：本地历史行情缓存和存档数据表 |
| `market-service/src/archive.rs` | 新增：资金费率快照、强平推送、持仓量和多空比补拉 |
| `market-service/src/monitor.rs` | 行情推送的连接函数改为可复用 |
| `market-service/src/routes.rs`、`main.rs` | 接入 `GET /api/signals`、`POST /api/signals/scan`（需要服务器令牌）和后台补算任务 |
| `market-service/src/store.rs` | 允许其他模块使用同一个数据库连接；提供历史缓存文件路径 |
| `app/api/signals/**`、`lib/market-service-proxy.ts` | 本机代理接口 |
| `lib/signal-types.ts`、`lib/signal-stats.ts` | 样本类型和统计计算（过滤、扣成本、分组） |
| `app/markets/signal-stats.tsx`、`use-signals.ts` | 「信号效果统计」面板 |

测试：

```bash
cd market-service && cargo test signals
```

（前端的 `lib/signal-stats.ts` 已删除，统计改在 `market-service/src/review.rs`，测试包含在 `cargo test` 里。）

### 小时级研究数据

研究页「研究数据」可以下载小时级数据，留给以后回测持仓几小时到几天的策略：

- **小时K线和资金费率**：两年的小时K线只有 1 分钟K线的六十分之一，100 多个合约几分钟到一两个小时就能下完，之后只补缺的部分。
- **合约全集包含已下架合约**：交易所列表里的 USDT 加密永续合约（含状态为 SETTLING 的已下架合约），
  加上币安公开数据仓库（data.binance.vision）里有、交易所列表里已经没有的合约。不包含股票、商品和指数合约。
  只看今天还在交易的币会漏掉跌到下架的那些，做多类策略的结果会偏乐观（幸存者偏差）。
  下架后币安仍返回成交额为 0 的平盘K线，读取时截掉。无法访问公开数据仓库时，只少了那部分很早下架的合约，页面会提示。
- 数据和 1 分钟K线缓存放在同一个 `monitor.history.sqlite` 里（`kline_1h`、`funding`、`contract_list` 表）。

#### 资金费率检验（已删除）

2026-11 做过一次「资金费率极端值」检验，2026-12 起主攻异动追踪，检验的代码和页面已删除，下载的数据保留。结论留在这里备查：

- 信号：每次结算时流动性前 100 名里，资金费率（按每 8 小时口径）从常态进入 ≤ −0.1% 或 ≥ +0.1%；下一根小时K线开盘进场；
  盈亏计入价格、持仓期间的资金费和按成交额分档的成本。主判据是费率恢复正常就平，最多 3 天，止损 8%。
- 数据：2024-11-26 至 2026-11-26，684 个合约（164 个已下架），3079 个信号。四个事先登记的假设全部未通过：

| 假设 | 笔数 / 独立事件 | 每笔平均 | 价格 / 资金费 / 成本 | 前半 / 后半 | 结论 |
|---|---|---|---|---|---|
| F1 负费率极端 → 做多 | 2228 / 1720 | −0.09% | −0.51% / +0.66% / −0.24% | +0.35% / −0.57% | 未通过 |
| F0 正费率极端 → 做空 | 848 / 744 | −0.63% | −0.52% / +0.13% / −0.24% | −0.74% / −0.54% | 未通过 |
| F2 正费率极端且前 24 小时下跌 → 做空 | 324 / 302 | −1.01% | −0.93% / +0.16% / −0.25% | −1.29% / −0.77% | 未通过 |
| F3 顺着拥挤方向 | 3075 / 2216 | −0.35% | +0.40% / −0.51% / −0.24% | −0.56% / −0.15% | 未通过 |

反向做（F1）能收到资金费，但价格平均继续往不利方向走，抵消掉了；顺着做（F3）价格确实延续，但付出的资金费更多。
另外 5 种出场方式也都没有通过。已下架合约的信号明显更差（F1：仍在交易 +0.03%，已下架 −1.10%），只看活着的币会高估结果。

On the docs deployment at `/playground`, press **Run** (or ⌘/Ctrl+Enter) to
execute a snippet. Switch languages with the tabs and load ready-made snippets
from **Examples…**.

### 异动体检

思路：监控到一个币异动（比如几十秒内暴涨），先看这个币当时的其他指标，再判断值不值得追。
告警确认后，后台马上给这条告警做一次「体检」，结果显示在监控中心的体检卡上，开了钉钉通知的话也附在推送末尾
（推送最多等体检 20 秒，体检先完成就马上发）。

六项指标，每项标「加分」（更值得顺着异动方向追）、「减分」或「中性」，取不到数据时标「缺数据」：

| 指标 | 数据来源 | 加分 | 减分 |
| --- | --- | --- | --- |
| 成交量 | 告警窗口成交额 ÷ 平时 | ≥ 5 倍 | — |
| 持仓量 | 币安 5 分钟持仓金额，告警前 15 分钟 | 增加 ≥ 1%（新资金进场） | 减少 ≥ 1%（主要是对手方平仓推动） |
| 爆仓 | 本地强平存档，告警前 5 分钟 | — | 推动方向的爆仓 ≥ 5 万且 ≥ 窗口成交额的 20%（可能是被爆仓挤出来的） |
| 资金费率 | 币安当前资金费率 | 对手方拥挤（上涨时 ≤ −0.05%） | 同方向拥挤（上涨时 ≥ +0.05%） |
| 大盘 | BTC 告警前约 5 分钟涨跌 | 绝对值 < 0.3%（个币独立行情） | 同方向 ≥ 0.5%（跟着大盘走） |
| 流动性 | 24 小时成交额 | ≥ 1 亿 | < 2000 万（滑点大） |

下跌异动按空头方向对称判断。注意：

- 这些标准是**经验规则，还没有用历史数据检验**，卡片和推送都写明了，只陈述加分和减分个数，不给买卖建议。
  下一步会用历史数据算出「和这次相似的异动过去追进去的结果」，再决定哪些指标真正有用、标准怎么调整。
- 爆仓数据来自程序自己记录的强平推送（实时存档），要覆盖告警前完整的 5 分钟：关闭存档（`PLAYGROUND_ARCHIVE=0`）或程序刚启动不到 5 分钟时，这一项显示「缺数据」。
- 原始数字（`facts`）和判断一起存在告警记录里，留给以后回测。
- 体检功能上线前的告警没有体检数据。

后端 `market-service/src/checkup.rs`（取数、判断规则和测试），接在 `monitor.rs` 的告警确认之后；
前端 `app/workbench/monitor/spike-checkup.tsx`、`lib/spike-checkup.ts`（含测试）。

### 工作台的页面与约定（2026-12 参考 arb-bot 重做）

按 `REFACTOR-PLAN.md` 分 6 个阶段把工作台从 Next.js 搬到 Rust 服务直接下发，旧的 Next 工作台已删除。

```bash
node scripts/start-rust-markets.mjs
```

脚本会自动找 cargo（PATH 里没有时去 `~/.cargo/bin` 和 `~/.rustup/toolchains` 找），终端里会打印「工作台：http://127.0.0.1:3000」。
也可以只起 Rust 服务：在 `docs/playground` 目录下运行 `market-service` 编译出的程序，它会自己读 `.env`，默认本机模式、端口 3000。

几条约定（参考 arb-bot）：

- **令牌不用手动粘贴**：Rust 下发页面时把本机令牌嵌进去，页面只对本机地址（127.0.0.1 / localhost）提供；
  本机接口要求请求发到本机地址、来源是本机页面或本机程序、令牌对上，挡住别的网站和 DNS 重绑定。服务重启后刷新页面即可。
- **安全响应头**：所有响应不缓存、不许被别的页面嵌入、不猜内容类型、不带来源；页面只许加载自己的脚本和样式；开启 gzip。
- **设置写错就不启动**：启动时一次性校验 `PLAYGROUND_*` 设置，写错的直接报错退出，不悄悄退回默认值。
- **后台任务守护**：异动监控、雷达、存档、交易检查、信号补算任一崩溃，记下原因并在 5 秒后自动重启。
  `GET /healthz` 如实反映状态（任务不在运行、异动监控进程离线、币安限频冷却中都返回 503 并写明原因），顶栏随时显示。
- **限频冷却**：币安返回 429 时这一路请求暂停 30 秒，418（临时封禁）暂停 120 秒，冷却期间不再发请求，避免被封 IP。
- **异动页**（第 3 阶段）：监控状态和今天的数字；最近告警的体检卡（可按方向筛选、只看加分多于减分），点开卡片就地看这个币的
  走势（1 分钟 K 线）、持仓金额、最近 1 小时爆仓、资金费率和基差、盘口价差和 ±1% / ±2% 深度、流通市值和下一次解锁
  （`GET /api/markets/coin`，后端一次算好，取不到的部分写明「没取到」）；实时雷达折叠在下面，展开才加载；全部异动记录可以隐藏。
- **策略页**（第 3 阶段）：异动规则和交易保护规则都能在页面上改，保存前右边按草稿规则预估最近 24 小时会告警几次
  （`POST /api/markets/background-monitor/preview`）；交易保护规则（`PUT /api/trading/limits`）模拟盘和实盘分开保存，
  放宽保护要勾选确认，保存后立即对新开仓生效。
- **持仓页**（第 4 阶段）：账户（权益、可用、今日已实现、浮动盈亏、累计和胜负笔数、今日亏损额度进度条）；交易保护（暂停 / 恢复、
  对账结果、一键全平）；每笔持仓一张卡；累计已实现盈亏曲线；交易记录（服务端分页筛选 `GET /api/trading/records`，
  隐藏 / 找回、不计入统计 `POST /api/trading/records`，详情里是订单、执行报告和盈亏核对）。平仓和一键全平先预览
  （`POST /api/trading/close/preview`、`GET /api/trading/close-all/preview`，现拉盘口算预估成交价和预估盈亏）再确认；
  实盘平仓手输币种名、一键全平手输「全平」，后端同样校验。确认期间不自动刷新；出错或结果未知就锁住按钮，核对后手动解锁。
- **设置页**（第 4 阶段）：币安账号（模拟盘 / 实盘）、钉钉推送、测试下单（预览 → 确认）和后台服务状态。密钥输入框是密码框，
  保存后清空，页面只显示是否已连接。表单骨架只画一次，定时刷新不会冲掉正在输入的内容。
- **复盘页**（第 5 阶段）：统计都在后端 `market-service/src/review.rs` 算好，页面只显示，每块结论用大白话写在最上面、明细折叠。
  - 异动信号统计（`GET /api/review/signals`）：历史扫描或实时告警的样本，按方向、成交额倍数、行情类型、成交额、成本筛选，
    看各种出场方式扣成本后能不能「可信」地赚钱、异动之后的走势、按某个指标分组对比；页面里可以开始新的历史扫描。
  - 告警影子记录（`GET /api/review/checkups`）：实时告警补算结果时把体检结论一起存进样本，按「哪项加分 / 减分」分组看之后
    5 / 15 / 60 分钟的走势，和全部告警对比，检验体检规则准不准。少于 30 个样本只写「样本太少」。
  - 成本校准（`GET /api/review/costs`）：真实成交的开仓滑点、平仓滑点（平仓单新记下发单前的最优价）和手续费，按现在的
    24 小时成交额分档，和回测假设的 0.14% ~ 0.5% 对比。
  - 持币集中度（点了才现查链上）和研究数据管理（更新、取消、删除）。
- **金额不改成字符串传**：页面只传用户手填的金额、杠杆、百分比，只显示后端算好的数；发给交易所的数量和价格由后端按精度取整后再转字符串。
- 页面代码在 `market-service/web/`：`js/util.js`（转义模板、数字和时间格式化，可在 Node 里测试）、`js/core.js`（请求、令牌、
  差量更新）、`js/app.js`（页签、定时刷新、主题、令牌面板）、`js/charts.js`（手画的 SVG 小图表）、`js/pages/*.js`（各页签）。新增文件要在 `src/web.rs` 里登记。
  `html` 模板插进去的值默认转义。调试构建直接读磁盘上的 `web/` 目录，改页面刷新浏览器即可。

### 当前代码结构（2026-12 重构后）

前面各节记录的是功能加入时的改动，其中的文件路径是当时的。2026-12 工作台搬到 Rust 服务后，对应关系如下。

**页面 `market-service/web/`**（Rust 直接下发，新增文件要在 `src/web.rs` 里登记）

| 位置 | 内容 |
| --- | --- |
| `index.html`、`style.css`、`theme.js` | 页面骨架、样式（明暗两套）、首屏前设置主题 |
| `js/util.js`、`js/core.js`、`js/charts.js`、`js/app.js` | 转义模板和格式化（有 Node 测试）、请求和令牌、手画 SVG 图表、页签和定时刷新 |
| `js/pages/spikes.js`、`strategy.js`、`positions.js`、`review.js`、`settings.js` | 五个页签 |

旧路径 `app/workbench/xxx`、`app/markets/xxx` 和只给它们用的 `lib/*.ts`（行情代理、信号统计、交易类型等）都已删除；
`app/` 和 `lib/` 里剩下的是代码运行器（`app/page.tsx`、`components/`、`lib/runners/` 等）和 Rust 用到的币种数据（`lib/*.json`）。

**研究框架**：`research/` 只记录毛收益，扣成本和「可信」判断在 `review.rs` 统一做（复盘页用）。

- `market-service/src/research/`：`fetcher.rs`（按节奏下载并缓存历史数据）、`dataset.rs`（小时级研究数据集）、
  `signals.rs`（分钟级异动扫描）、`detectors.rs`（雷达和回测共用的探测规则）、
  `exits.rs`（止损止盈和出场方式模拟）、`job.rs`（扫描、下载共用的任务状态：同一时间只跑一个，重启后显示为中断）。
- `review.rs`：按成交额分档的成本、独立事件编号、前后两半、「可信」标准和分组（原来的 `lib/research-core.ts`、
  `lib/signal-stats.ts` 搬过来的）、告警影子记录和成本校准，以后新的回测也复用这一套。
- 原 `market-service/src/research.rs`（币种调研：市值、持币、解锁）改名为 `coins.rs`。

**其余拆分的后端文件**（只移动代码，行为不变）

| 文件 | 子模块 |
| --- | --- |
| `trading.rs` | `trading/settings.rs`（账户设置）、`records.rs`（交易记录结构）、`exchange.rs`（ccxt 下单接口）、`execute.rs`（开仓、平仓、到期检查）、`reconcile.rs`（对账和补全成交）、`guard.rs`、`overview.rs` |
| `routes.rs` | `routes/market.rs`、`monitor.rs`、`orders.rs`、`research.rs` |
| `radar.rs` | `radar/state.rs`（数据和解析）、`radar/snapshot.rs`（给页面的快照） |
| `liquidation.rs` | `liquidation/loader.rs`（取数和缓存）、`liquidation/model.rs`（估算模型） |
| `tokenomics.rs` | `tokenomics/events.rs`（解锁事件的解析与合并） |

**公共行情请求**：`binance.rs` 原来只有一个 ccxt 客户端，所有公共请求排队一个个发，翻页下载历史时会拖慢监控和页面。
现在有 4 个客户端轮流使用，不同请求可以同时等待币安返回。每个客户端各自限速，间隔放大到 4 × 50ms，
所以合起来的请求速率上限和原来一样，不会更容易触发币安的频率限制。下单仍然用每个账号单独的客户端，按顺序发出。

测试：

```bash
(cd market-service && cargo test)          # Rust：100 个
node --test scripts/*.test.mjs market-service/web/js/*.test.mjs   # 前端：11 个（旧 Next 工作台的 57 个随模块一起删除，逻辑已在 Rust 里测）
```

## Deploy with Docker (recommended for any shared/public host)

Running user code directly on a host is unsafe (see **Sandboxing & safety**).
The Docker setup makes the **container the trust boundary** — user code can only
touch the container filesystem; the host is unreachable.
Use Docker Compose 2.17 or newer for the named CCXT Rust SDK build context.

```bash
cd docs/playground
PLAYGROUND_AI_URL=http://<host>:<port>/v1/chat/completions docker compose up --build
# → http://localhost:3000
```

The image starts the compiled Rust market service alongside Next.js. It
bundles every runner runtime (Node, Python, PHP, Go, .NET) with CCXT
pre-installed and the Go/C# build caches **warmed at build time**, so first runs
are fast. Pass `--build-arg PLAYGROUND_DISABLED=go` (and/or `csharp`) to keep a
compiled language **install-only** — an escape hatch for a small host where
compiling ccxt-go (~5 GB) would OOM. Pass `--build-arg NEXT_BASE_PATH=/playground`
to serve under a sub-path. `docker-compose.yml` enforces the host protections:

- **minimal bind mounts** → the only host paths mounted are the two append-only
  log dirs (`/var/log/ccxt-playground/{app,proxy}`); nothing else on the host
  filesystem is reachable. (A run shares the app container's fs, so it could write
  to the app log dir — bounded by logrotate below — but cannot escape it; the proxy
  log lives in the separate proxy container, out of a run's reach.)
- **`mem_limit` / `cpus` / `pids_limit` + `--init`** → a user can't exhaust host RAM/CPU, fork-bomb it, or orphan processes;
- **non-root + `no-new-privileges` + `cap_drop: ALL`** → minimal blast radius;
- **egress allowlist** → the app runs on an internet-less `internal` network. All
  outbound goes through the `egress-proxy` (squid) sidecar, which permits the
  exchange API domains generated from CCXT (`proxy/`). Mining pools, C2,
  data-exfil endpoints, and the host's neighbor services are all unreachable —
  even via a raw socket, because the app has no other route out;
- **no inference credential in the container** — the app posts to the endpoint in
  `PLAYGROUND_AI_URL` (deployment-local, reached directly via `NO_PROXY`); that
  endpoint holds the credential, so a run that reads the server's env finds
  nothing worth stealing. Run children also get a scrubbed env;
- **submission logging** → every `/api/run` and `/api/ai` request is logged as
  JSONL (`lib/log.ts`) for abuse inspection. In production the deploy points
  `PLAYGROUND_LOG_FILE` at a host-mounted file (`/var/log/ccxt-playground/app/`)
  and bind-mounts the squid access log (`/var/log/ccxt-playground/proxy/`), so both
  the submitted code and every outbound exchange request survive container swaps and
  the nightly clean. A logrotate config (`/etc/ccxt-playground/logrotate.conf`,
  hourly cron) hard-caps each at `size 25M × rotate 4` (compressed) so logs can't
  fill the disk; each container's Docker stdout json log is capped via `--log-opt`;
- **daily clean** → the deploy installs a cron that restarts the container nightly
  to wipe any in-container state (runs are already killed at their timeout).

### Egress allowlist — how it stays "exchanges only"
`proxy/generate-allowlist.mjs` instantiates every CCXT exchange and extracts the
hostnames from each `exchange.urls.api`/`urls.test`, producing the squid
`dstdomain` allowlist at proxy-build time. So the permitted set is exactly the
exchange API hosts for the bundled CCXT version (currently ~250 rules). The
production canary smoke test makes real exchange calls *through* the proxy, so a
mis-generated allowlist that blocked exchanges would fail the smoke and abort the
deploy — the egress path is verified on every release.

Code from different users *can* see each other inside the container — that's an
accepted trade-off; the boundary is host-vs-container, not run-vs-run. Note this
also means a run can read the server process's env via `/proc` inside the
container — which is precisely why no inference credential lives there; the
assistant's credential stays behind `PLAYGROUND_AI_URL`.

Verified: from inside the container a run **cannot** read or write host files
(the host `.env.local` doesn't exist there, writes to host paths fail), sees only
the container's `/etc/hosts` and a non-root `/home/playground`, and a crash
(even a hard `SIGILL`) leaves the server healthy.

> **Build on the target architecture.** CCXT's Python wheels crash (`SIGILL`) under
> Docker Desktop on Apple Silicon (arm64) — Python is skipped there and the build
> continues. On a normal **amd64 Linux server** (or native arm64 hardware) all
> runtimes work. To build directly from `docs/playground`, run
> `docker build --platform linux/amd64 --build-context rust_sdk=../../rust .`.

## Production: docs.ccxt.com/playground

Live deploy is automated by [`.github/workflows/deploy-playground.yml`](../../.github/workflows/deploy-playground.yml)
(modeled on the Fumadocs workflow, same box + secrets). On push to `master` under
`docs/playground/**` (or manual dispatch) it: builds the amd64 image on a native
runner → pushes to `ghcr.io/ccxt/ccxt-playground` → SSHes to the docs box →
runs a **canary** on a temp port → smoke-tests (homepage + a real `6*7→42` TypeScript
run) → promotes to the live container only if green (else leaves the old one up).

It's served behind the existing nginx as `location /playground` → the app's
**static IP on the internal network** (`http://172.31.0.10:3000`), alongside the
Fumadocs site at `/`. (Publishing a host port doesn't work on a Docker
`internal` network, but the host can route *into* it — so nginx targets the
container's fixed internal IP, and the container still has no route *out* except
via the egress proxy.)

**All six runnable languages (TypeScript/Python/PHP/Go/C#/Java) run in production.**
The Go warm build (~5 GB peak) happens on the GitHub-hosted build runner, not on
the docs box; the run container's 3 GB cap covers warm `go run`s plus concurrent
Java JVMs (`-Xmx512m` each). On a small box, add `PLAYGROUND_DISABLED=go,java`
to the workflow's build-args to make them install-only again.

One-time box setup (already done on the current box):

- `/root/ccxt-playground.env` (root-only) holding `PLAYGROUND_AI_URL=...`
- the nginx `location /playground` + rate-limited `location /playground/api` block
- GitHub repo secrets reused from the Fumadocs deploy: `DOCS_DEPLOY_SSH_KEY`,
  `DOCS_DEPLOY_KNOWN_HOSTS`, `DOCS_DEPLOY_HOST`, `DOCS_DEPLOY_USER`.

The deploy puts the app on the internal network behind the egress proxy and
installs the nightly-restart cron automatically.

## Runtimes

`npm run setup-runtimes` provisions isolated, pinned CCXT installs:

- **TypeScript** uses the playground's own `node_modules/ccxt` (run natively by Node — nothing extra).
- **Python** → `runtime/python/.venv` (`pip install ccxt`)
- **PHP** → `runtime/php/vendor` (`composer require ccxt/ccxt`)
- **Go** → `runtime/go` module (`go get github.com/ccxt/ccxt/go/v4`) with its build
  cache **pre-warmed** (cold build of ccxt is ~45s; warm runs ~2s). Needs Go 1.24+.
- **C#** → `runtime/csharp/app` project (`dotnet add package ccxt`) restored and
  build-warmed. Needs the .NET SDK.
- **Java** → `runtime/java/libs` (`io.github.ccxt:ccxt` + transitive jars resolved
  from Maven Central; latest release unless `CCXT_JAVA_VERSION` is pinned) plus a
  precompiled `Playground` proxy helper in `runtime/java/classes`. Needs JDK 21+
  and Maven at provision time (Docker resolves the jars in a throwaway build
  stage, so Maven never ships in the image).

Python and PHP fall back to the surrounding monorepo's CCXT (`../../python` via
`PYTHONPATH`, `../../ccxt.php`) if not provisioned. Go, C# and Java show a "run
setup-runtimes" message until provisioned (no fallback — they need the warm
cache/restore/resolved jars to be fast).

## Sandboxing & safety

User code runs in `lib/runners/sandbox.ts` with:

- **scrubbed env** — the child process only sees `PATH`/`HOME`/`LANG`, never the
  server's secrets;
- **hard timeout** — the whole process group is `SIGKILL`ed after
  `RUN_TIMEOUT_MS` (default 15s);
- **output cap** — combined stdout/stderr is bounded (256 KB);
- **throwaway cwd** — each run gets a temp dir that is deleted afterwards.

Those bound a runaway loop, but they do **not** sandbox the filesystem, memory,
or network: code run directly on the host can read/write any file the server
user can (including secrets), allocate until OOM, and make arbitrary network
calls. So **running `npm run dev` directly is for local, trusted use only.**

For anything shared or public, use the **Docker deployment above** — the
container is the boundary (no host mounts, mem/cpu/pids limits, non-root). Still
recommended on top:

1. Put `/api/run` behind rate limiting and a per-IP concurrency cap.
2. Restrict the container's outbound network to exchange hosts if you want to be strict.
3. For untrusted multi-tenant use where runs must not see each other, run each
   execution in its own throwaway container (or gVisor) rather than the shared one.

## How Java runs (and how it reaches exchanges)

Java runs server-side like Go/C# (`lib/runners/java.ts`): each run is compiled
in a throwaway dir (the snippet must be `public class Main`) and launched
against the pre-resolved `runtime/java/libs/*` classpath. Runs go through a
generated `Launcher` that calls `Main.main` and then forces JVM exit —
ccxt-java's pro `close()` leaves Netty's shared event loop alive, so a `watch*`
snippet's JVM would otherwise linger until the hard timeout after `main`
returns.

One wrinkle the other languages don't have: **ccxt-java ignores proxy env
vars** (`System.getenv` never appears in `io/github/ccxt/**`), and its REST
client (`java.net.http.HttpClient`) defaults to *no* proxy. The runner therefore
parses `HTTPS_PROXY`/`HTTP_PROXY` into JVM flags
(`-Dhttps.proxyHost/-Dhttps.proxyPort/-Dhttp.*`), which `HttpClient` honors.
WebSockets are a separate path: ccxt's Netty `WsClient` ignores those flags and
only reads the exchange's own `wssProxy` field, so `watch*` snippets construct
exchanges via `Playground.proxy(new Binance())` — a tiny helper precompiled
into `runtime/java/classes` that sets `httpsProxy` + `wssProxy` from the env
(no-op outside the playground).

## Layout

```
app/
  page.tsx              playground shell (state lives here)
  api/run/route.ts      POST {language, code} -> execution result
  api/ai/route.ts       POST {messages, language, code} -> streamed completion
components/             Toolbar, Editor (Monaco), OutputPanel, AssistantPanel
lib/
  languages.ts          language metadata
  examples.ts           starter snippets per (example, language)
  runners/              sandbox + ts/python/php runners + dispatcher
  ai/assistant.ts       endpoint config + system prompt
scripts/setup-runtimes.sh
```
