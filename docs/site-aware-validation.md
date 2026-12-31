# 網站負荷與續傳驗收

本次採用 Windows x64 一般使用者權限、PowerShell 7、Firefox 143.0 及本機受控 HTTP 來源。沒有對真實網站發出下載、測速或壓力測試。原案例的實際限流或失敗原因仍未知。正式 EXE 與測試用 Native host 分開建置。專案指定 MSVC，但本機的 `link.exe` 是 uutils。因此沿用 GNU 建置方法，使用已安裝的 Rust 1.96.1 及 `--ignore-rust-version`，沒有修改專案工具鏈設定。

## 同機對照

使用 `tests/site_load.rs`，每個情境每版各跑一次。舊版為 v0.5.0 原始碼，另帶相同測試及原版預期值 111。新版為實作期間的 GNU 測試組建。兩者都使用 `profile.test.package.curl-downloader.debug=1`。時間由開始命令計至引擎回報完成，不計其後核對 SHA-256 的時間。每份成品均通過 SHA-256。下表記錄單次結果，未估算統計誤差。

| 本機情境 | 版本 | 秒 | 有效 MiB/s | 內容 GET | 來源寫出 B | CPU 秒 | 峰值 RSS MiB |
|---|---|---:|---:|---:|---:|---:|---:|
| 220.10 MiB，智能上限 1 | v0.5.0 | 23.173 | 9.50 | 111 | 230791578 | 10.000 | 465.70 |
| 同上 | 新版 | 1.081 | 203.55 | 1 | 230791578 | 6.531 | 465.36 |
| 80 MiB，每路限速 | v0.5.0 | 5.854 | 13.67 | 40 | 83886080 | 2.703 | 185.75 |
| 同上 | 新版 | 13.288 | 6.02 | 3 | 83886080 | 2.719 | 185.45 |
| 80 MiB，共用頻寬 | v0.5.0 | 28.497 | 2.81 | 40 | 83886080 | 4.672 | 185.38 |
| 同上 | 新版 | 21.946 | 3.65 | 3 | 83951616 | 2.891 | 185.46 |

- 每個案例另有一次首位元組探測，沒有跳轉。測試站每個回應均關閉連線，故此處連線數為內容 GET 加 1。兩個 80 MiB 案例每 8 ms 寫入 32 KiB，分別使用獨立及共用時間表。新版每路獨立限速時較慢，換取更少請求。共用頻寬時，交接前伺服器額外寫出 65,536 B，不能由寫出量推論客戶端已收到或重複寫入該數量。220.10 MiB 案例核對所有請求範圍連續且不重疊。
- CPU 及常駐記憶體 RSS 每 50 ms 採樣整個測試程序及其子程序，包含資料生成、伺服器、引擎和雜湊核對。所有案例引擎記錄同時最多一個 curl 子程序。短命程序可能漏採。來源寫出量按測試站成功寫出的內容計算，並非網卡流量。另以引擎的部分檔增量核對實收，以確認重抓案例核對重複量。舊版沒有等價的接收計數器。
- 同一新版 128 MiB 每路限速對照中，單線 33.68 秒，智能兩路 19.24 秒。704 MiB 受控測試中曾以完整採樣窗口驗證 32 路，低於伺服器短時觀察的峰值。另一組 128 MiB 來源超過四路即回傳 429，觀察到四次拒絕，降速後完成，實收 134217728 B，重複 0 B。這些是開發期間的調校紀錄，不能外推為網站上限或每次加速幅度。

## 主要回歸情境

- `tests/adaptive.rs` 覆蓋單線、固定及智能模式、手動頻率、跨站跳轉共用 CDN、拒絕分段、版本替換、原入口更新、確認重抓前保留舊進度、111／257 段舊任務、暫停及重啟。未達 10% 的波動、剛好 10%、25%、50% 及超過 50% 另由引擎測試核對。
- 真實時鐘長測分開執行。八次退避完成並停止用時 1384.71 秒。30 分鐘等待案例在 10 分鐘時關閉引擎，5 分鐘後重啟，總用時 1806.66 秒。另一次測試以 30 秒停滯提示、60 秒重連及自 1 MiB 處續傳為準。這些測試分階段執行，最終修訂只重跑有影響的案例。
- `tests/proxy_flow.rs` 的 HTTP Proxy 先回 CONNECT 200 再中斷，第二次回 407。原站沒有收到直連，任務要求 Proxy 密碼。Firefox 授權失效和恢復由引擎整合測試驗證。診斷按鈕測試直接以 egui 輸入按下及放開，核對交予系統剪貼簿的文字命令，不讀寫使用者原有剪貼簿。

## 重現方式

在乾淨副本執行。長測及對照採用本機測試配置，請分開執行以免互相爭用資源。

```powershell
cargo fmt --all --check
$toolchain = '+1.96.1-x86_64-pc-windows-gnu'
$common = @('--locked', '--offline', '--ignore-rust-version', '--target', 'x86_64-pc-windows-gnu')
cargo $toolchain clippy @common --all-targets -- -D warnings
cargo $toolchain test @common --no-fail-fast -- --test-threads=3
cargo $toolchain test @common --test adaptive -- --ignored --test-threads=1 --nocapture
cargo $toolchain test @common --config profile.test.package.curl-downloader.debug=1 --test site_load -- --ignored --test-threads=1 --nocapture
$env:SITE_LOAD_SHARED = '1'
cargo $toolchain test @common --config profile.test.package.curl-downloader.debug=1 --test site_load -- controlled_bandwidth --ignored --nocapture
Remove-Item Env:SITE_LOAD_SHARED
node --test firefox-extension/tests/*.test.js
```

## 整合與封裝結果

- `adf6988` 乾淨副本的 Rust 預設測試通過 223 項，失敗 0 項，預設略過 11 項。略過項目包括上述單獨執行的長測、效能對照，以及未執行的三項互動桌面測試和舊版 `local_throughput`。本次完整測試用 `profile.test.package.curl-downloader.debug=0` 及 `codegen-units=128`。
- `c2f82f2` 修正剛好 10% 增幅的浮點比較，另加 HTTP 日期等待案例。重跑增幅邊界、HTTP 日期及加線與共用瓶頸三項均通過。工作目錄的 rustfmt 及全目標 Clippy 均通過，交付版本的乾淨副本亦通過全目標 Clippy。Firefox 的 Node 測試 112 項全部通過。
- 由 `c2f82f2` 乾淨副本產生一般 release EXE 與隔離的測試 EXE。XPI 來自 `adf6988`，兩版的擴充套件及腳本完全相同。未合入工作目錄原有的檔案總管及視窗修改。未更改版本號、簽署或發佈。
- XPI 封裝檢查、Native host manifest、一般 EXE 最小化背景啟動通過。隔離 Firefox 143.0 經實際 Native Messaging 分別完成單線、固定、智能及智能上限。單線沿用網站規則，固定模式明確覆寫該規則並保留四段。四次成品 SHA-256 均為 `56fdbc380d9168573d8269a624e57c8b18af8da21b732cd33f4fb74a0bd5993a`。這批小檔觀測並行峰值均為 1，大檔加線另由引擎測試驗證。

| 本機驗收產物 | 大小 B | SHA-256 |
|---|---:|---|
| `CurlDownloader.exe` | 28914176 | `D5DB347A4B7D2D9818897BF09C931C03181C2715598F507BEF31606F8AC80B29` |
| `curl-downloader.xpi` | 41237 | `8434D3509F910B54F579869D31CDC2C4EA52CB47B6B2186C4BDAC62A77E7798A` |

## Windows 桌面驗收

隔離測試 EXE 通過系統匣雙擊還原及 `show_window` 顯示原視窗。原始背景控制器測試在前景焦點斷言逾時。獨立診斷期間同一工作階段有 LogonUI，整段未取得任何前景視窗。臨時診斷副本保留該失敗並延後回報，確認手動關閉、被動查詢、明確重啟及檔案解鎖均完成。未修改正式測試或視窗焦點邏輯。

解鎖桌面後，以同一個隔離測試 EXE 重跑原版 `scripts/test-minimized-background-controller.ps1`，完整通過並以退出碼 0 結束。確認系統匣雙擊可還原視窗，`show_window` 能將同一視窗帶到最前。手動關閉、被動查詢、明確重啟及檔案解鎖亦全部通過。測試後未發現殘留的 CurlDownloader 程序或臨時 Firefox Native host 註冊。
