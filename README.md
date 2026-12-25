<div align="center">

# DegenView: the free, open source TradingView alternative

Charts for crypto, stocks, forex and prediction markets, with Pine Script v6 that runs on your own machine.
No account. No subscription.

[![Latest release](https://img.shields.io/github/v/release/degenview/degenview?include_prereleases&label=release)](https://github.com/degenview/degenview/releases)
[![Downloads](https://img.shields.io/github/downloads/degenview/degenview/total)](https://github.com/degenview/degenview/releases)
[![Stars](https://img.shields.io/github/stars/degenview/degenview)](https://github.com/degenview/degenview/stargazers)
[![License](https://img.shields.io/github/license/degenview/degenview)](LICENSE.md)
![Platforms](https://img.shields.io/badge/macOS%20%7C%20Windows%20%7C%20Linux-lightgrey)

[Website](https://degenview.app) · [Download](#download) · [Docs](https://docs.degenview.app) · [Compare with TradingView](https://degenview.app/tradingview-alternative/)

<br>

![DegenView showing a BTCUSDT candlestick chart with a volume panel, RSI, EMA, a Pine overlay and a MACD pane](assets/screenshots/hero.png)

</div>

## 本仓库修改说明（中文增强版）

本仓库是基于上游 [`degenview/degenview`](https://github.com/degenview/degenview)（`v0.6.0-rc.57`，GPL-3.0-only）的个人修改版，面向 A 股使用场景增加了以下功能与修复。原项目未改动的功能保持上游行为。

### 1. 东方财富 A 股行情与自选股同步

- **新增东方财富 A 股数据源**：支持上海、深圳、北京市场的 K 线、代码/名称/拼音搜索和批量自选报价（`crates/market/src/eastmoney/`、`crates/market-core/src/market/grammar/eastmoney.rs`）。
- **东方财富自选股自动同步**：在 **设置 → 券商 → 自选股同步** 中使用东方财富账号登录一次（使用独立的持久化 Edge 配置目录），之后同步会直接复用登录态读取账号内的自选股并导入本地 `东方财富自选` 列表，无需手动粘贴股票代码。
- **按行业板块分类**：同步时批量查询东方财富行业分类（`RPT_F10_BASIC_ORGINFO` 的 `EM2016` 一级行业），按“医药生物、食品饮料、金融……”等板块分组，每个板块按股票数量降序排列；ETF、指数等无行业数据的标的归入末尾的“其他”。
- **自选股清零/覆盖重建**：每次同步采用覆盖式导入，先清空 `东方财富自选` 的旧条目和旧板块，再按本次账号数据重建，避免重复股票或已删除股票残留（即“自选股清零”后重新写入）。
- **只保留东方财富入口**：移除了同花顺、通达信入口以及此前“粘贴代码导入”的临时方案，设置页仅保留东方财富自选股同步。
- **本地 K 线缓存**：后台自动把自选股中的东方财富标的日 K（首次拉取上市以来全量，之后增量刷新）以及板块分钟线存入本机 `candle-archive.sqlite`，东方财富 K 线接口不可达时图表自动读本地缓存（只保存在本机，不随仓库或安装包分发）。
- **K 线多备用源**：东方财富 K 线失败、返回畸形数据或短页时，依次用腾讯 K 线（三入口轮换，日 K 按日期分段取到上市，修正 688/689 成交量单位，支持北交所）和同花顺日 K 兜底，再读本地缓存；板块 `BK` 仍以东财 + 本地缓存为准。
- **本地东财数据一键同步**：自选股标题栏的刷新按钮（或更多菜单“从东财本地数据同步”）读取本机东方财富客户端已下载的 `.dat` 文件并导入 `candle-archive.sqlite`（沪/深个股日 K 与 5/15/30/60/120 分钟、板块 1m/5m/日 K 及折叠 15/30/60 分钟，不限于自选股）。客户端目录自动识别（注册表、运行中的 `mainfree.exe`、各盘 `eastmoney` 目录扫描），安装在不同目录（如 `C:\eastmoney\dfcf\data`、`C:\eastmoney\swc8\data`）也能找到；识别不到时可从更多菜单“设置东财数据目录…”手动填写或浏览数据目录/安装目录，留空保存则恢复自动查找。
- **修复 A 股自选全部显示 ⚠ / 无报价**：修复了两个问题：
  1. 东方财富行情域名始终绕过系统代理（包括 PAC 自动代理）并强制 IPv4 直连，避免本机代理链路导致 `push2.eastmoney.com` 的 TLS 连接被关闭；
  2. 东方财富上游返回错误时正确识别未登录/空列表，不再误报为“自选股是空的”。
  该修复对应 `src/service/net/agent.rs`、`src/service/net/http.rs`、`src/service/watchlist_sync.rs` 等文件。

### 2. 图表与界面

- **个股信息单行显示**：图表卡片顶部的个股名称、代码、交易所、最新价和涨跌信息合并到同一行显示（`src/ui/chart/card/header.rs`、`frame.rs`、`mod.rs`）。
- **隐藏 A 股图标**：A 股图标不再显示；相关 favicon/官网图标代码保留，`src/service/image/icon.rs` 中的 `EASTMONEY_ARTWORK` 开关可重新启用。
- **价格轴自动适配**：新增“自动（适配屏幕）”价格轴操作，可通过图表导航按钮和价格轴右键菜单切换自动缩放（`src/ui/chart/buttons.rs`、`scale_menu.rs`、`src/model/chart/price_scale.rs`、`src/workspace/chart/context/mod.rs`）。

### 3. 构建与运行

- 目标平台：Windows x64，版本 `v0.6.0-rc.57`。
- 构建命令：`cargo build --release`
- 可执行文件：`target/release/degenview.exe`
- 本地数据目录：`%APPDATA%\es.nico.degenview`（自选股列表、东方财富登录态 Browser Profile、SQLite 数据库均不随源码上传；构建产物 `target/` 已由 `.gitignore` 忽略）。

> 说明：本修改版遵循原项目的 GPL-3.0-only 许可证；上游原有的下载、Homebrew 和更新器链接仍然指向官方仓库。

## Why DegenView

- **Free and open source.** GPL-3.0, no paywalled features.
- **No account.** Install it and start charting.
- **Private.** Your scripts, alerts, watchlists and portfolios stay on your device.
- **Native and fast.** Built in Rust for macOS, Windows and Linux.

## Features

### Markets

- **Crypto** from Binance, Coinbase, OKX, Kraken, Bybit, Bitget, KuCoin, Gate.io, MEXC, Bitvavo, Bitstamp, Bitpanda (with a free API key), Robinhood, Hyperliquid, CoinGecko and on-chain DEX pairs, searchable side by side.
- **Crypto market caps**: `TOTAL`, `TOTAL2`, `TOTAL3`, `BTC.D`, `ETH.D` and `USDT.D` as candle charts, named as on TradingView (`CRYPTOCAP:TOTAL`), from CoinMarketCap's website data with no key. In search, watchlists, alerts, indicators and Pine.
- **Binance, Bybit and Bitget perpetual futures** (USDⓈ-M, linear, inverse and USDT-margined) next to spot, written `BTCUSDT.P`, with their own history and live candles, and on Binance and Bybit their order book.
- **US stocks and ETFs** through Yahoo Finance with no key, or through Alpaca with a free key for its feed and longer intraday history.
- **Russian shares and funds** from the Moscow Exchange (MOEX) with no key: charts, search by ticker or company name and watchlist prices, 15 minutes delayed as the exchange publishes them for free.
- **Chinese A shares and indices** (Shanghai, Shenzhen and Beijing) from Eastmoney (东方财富) with no key: charts, search by code, name or pinyin, and watchlist prices.
- **Forex, metals and index CFDs** through Oanda or Tiingo, in charts, symbol search and watchlists. Oanda needs your account ID and access token, of a live or a practice account; Tiingo needs your own free API token.
- **Vietnamese shares and indices** (HOSE, HNX and UPCOM) from Vietcap, with no key.
- **Forex, metals, oil, indices, US shares, crypto and Turkish bazaar gold** from [biquote](https://biquote.io), with no key and nothing to set up. Prices are indicative and the chart history is short.
- **Your own data** as ordinary markets: files, web APIs, streams and SQLite databases, or values pushed from a script, as `CUSTOM:` symbols.
- **MetaTrader 5** prices from your own broker (forex, metals, indices, shares), through the free [DegenView MT5 Bridge](https://github.com/degenview/mt5-bridge) for Windows. [Setup](https://docs.degenview.app/markets/metatrader).
- **Prediction markets** from Polymarket and Kalshi, charted as probabilities.
- **Market-wide gauges** such as Crypto Fear and Greed and Altcoin Season.
- **Live prices** streamed in real time, with watchlists and a quick symbol search on `⌘K` or `Ctrl+K`.

### Charting

- **18 chart types** including Candles, Heikin Ashi, Renko, Kagi, Line Break and Point and Figure.
- **80+ drawing tools**: trend lines, channels, Fibonacci, Gann, chart patterns, Elliott waves, position and forecast tools, notes and more.
- **25+ indicators** with a searchable picker and live previews.
- **Compare** any number of markets on one chart, in percent or log scale.
- **Flexible layouts**: grids of charts, colour-linked tabs, saved layouts and chart templates.
- **Bar replay**: step back in time and trade the market again with no lookahead.
- **Screenshot Studio** for sharp chart images you can copy, save or share.

### Pine Script

Write TradingView-style Pine Script v6 and run it locally. Nothing is uploaded.

- **Other markets by TradingView-style names**: `request.security` reads `CRYPTOCAP:TOTAL`, `NASDAQ:AAPL` or `BINANCE:ETHUSDT`.
- **Pine Studio** with a script library, a smart editor and a live preview chart.
- **Step debugger** and **profiler** to find bugs and slow lines fast.
- **20 bundled Pine indicators** such as Ichimoku Cloud, MACD, VWAP and Stochastic.
- **Vibe-code your indicators.** Describe what you want in plain English and the AI assistant writes, compiles and fixes the script for you, using your own API key.
- **Editor themes** to match your taste.

| Step debugger | Profiler |
| :---: | :---: |
| ![Pine Studio paused on a breakpoint, with variables, watches and the call stack](assets/screenshots/pine-debugger.png) | ![Pine Studio profiler showing per-line time bars and the hottest lines and blocks](assets/screenshots/pine-profiler.png) |

### Alerts

- **Price alerts** that cross above or below a level, once or repeating.
- **Pine alerts** fired by your own scripts.
- **Notifications** in the app and on your desktop, plus **webhooks** to reach other tools.
- **Background alerts on macOS**, even after you quit the app.

### Trading and portfolio

- **Paper trading** with market, limit and stop orders, shown right on the chart.
- **Portfolios** with a transaction ledger, profit and loss, allocation and history.
- **Multiple currencies**: USD, EUR, GBP, JPY, CHF and BTC.
- **CSV import and export**, including CoinMarketCap exports.

### MCP server

Let an AI assistant or automation tool work with DegenView through the [Model Context Protocol](https://modelcontextprotocol.io).

- **Read** charts, candles, indicator values, quotes, company fundamentals, watchlists and portfolios.
- **Change** charts, timeframes, indicators, drawings and watchlists.
- **Vibe-code from your own AI tool**: write Pine scripts, check them and put them on a chart.
- **Manage** price alerts and paper trades.
- **Stay in control**: off by default, local only and permission based. Deletes and orders wait for your approval in the app.

### Extras

- **Session statistics** that show how often gaps fill, prior-day levels break and weekdays behave, with sample sizes.
- **Light and dark themes**, and sessions that come back as you left them.

## Download

Get the latest build from the [releases page](https://github.com/degenview/degenview/releases) or pick your platform.

| Platform | Install |
| --- | --- |
| **macOS** (Apple Silicon) | Open the `.dmg` and drag DegenView to Applications, or use Homebrew |
| **Windows** (x64 and ARM64) | Run the `-setup.exe`, or unzip the portable `.zip` |
| **Linux** (x64 and arm64) | Use the `.tar.gz` or the Flatpak bundle |

DegenView updates itself from inside the app.

<details>
<summary>Homebrew</summary>

```bash
brew install --cask degenview/degenview/degenview      # latest final release
brew install --cask degenview/degenview/degenview@rc   # latest release candidate
```

</details>

<details>
<summary>Linux notes</summary>

Unpack the tarball and add a launcher and icon:

```bash
install -Dm755 degenview "$HOME/.local/bin/degenview"
install -Dm644 degenview.png "$HOME/.local/share/icons/hicolor/512x512/apps/degenview.png"
install -Dm644 degenview.desktop "$HOME/.local/share/applications/degenview.desktop"
```

Or install the sandboxed Flatpak:

```bash
flatpak install --user DegenView-<tag>-linux-<x64|arm64>.flatpak
flatpak run es.nico.degenview
```

Flatpak bundles do not update themselves, so download the next one from the releases page.
Linux needs glibc 2.35 or newer. On an older distro, use the Flatpak.

</details>

<details>
<summary>Windows notes</summary>

The installer needs no admin rights and keeps your data when you remove it. It is not signed yet,
so SmartScreen may ask you to approve the first launch.

</details>

Want to build it yourself? See [BUILDING.md](BUILDING.md).

## Learn more

- [User guide](https://docs.degenview.app) for markets, charts, Pine Studio, alerts and more
- [BUILDING.md](BUILDING.md) to build from source and package a release
- [Architecture](docs/architecture.md) for contributors

DegenView is an independent project and is not affiliated with TradingView.

## Star History

<a href="https://www.star-history.com/?repos=degenview%2Fdegenview&type=date&legend=top-right">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=degenview/degenview&type=date&theme=dark&legend=bottom-right" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=degenview/degenview&type=date&legend=bottom-right" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=degenview/degenview&type=date&legend=bottom-right" />
 </picture>
</a>

## License

DegenView is licensed under the [GNU General Public License v3.0 only](LICENSE.md) (`GPL-3.0-only`).
The fonts built into the app keep their own licences, see [Licensing](docs/licensing.md).
