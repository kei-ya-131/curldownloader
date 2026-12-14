# 智能分段下載 Windows 驗收紀錄

## 建置與範圍

本機使用一般使用者權限、PowerShell 7 及 Windows x64。專案標準仍為 Rust 1.97.1 MSVC。本機 PATH 的 `link.exe` 指向 uutils，未能用作 MSVC linker。GNU 的 `stable-x86_64-pc-windows-gnu` 別名缺少可用元件，改用已安裝的 `1.96.1-x86_64-pc-windows-gnu`。沿用專案 GNU 路徑的 `--ignore-rust-version`，沒有改系統設定。可用以下命令在獨立的建置目錄重現。建置腳本會覆寫該目錄內的 `dist/CurlDownloader.exe`。

```powershell
pwsh -NoProfile -File scripts/build-release-gnu.ps1 -Toolchain 1.96.1-x86_64-pc-windows-gnu
pwsh -NoProfile -File scripts/package-firefox-extension.ps1 -OutputPath dist/curl-downloader.xpi
node --test firefox-extension/tests/*.test.js
```

本次交付將 EXE 和 XPI 放在 `dist/release-0.5.0/`，保留舊版產物。正式 EXE 從 `git archive 98dbe3c` 的原始碼建置，沒有混入工作區的 Explorer 變更。測試專用的 `smoke-test-native-auth` 使用獨立輸出目錄，發行包不包含該版本。

## 本機效能比較

使用同一部電腦及 debug 測試程式，透過 EngineHarness 驅動真實引擎與 curl。固定 32 MiB 內容，按每 4 KiB 所在位置產生測試資料，伺服器每 8 ms 送 32 KiB。每路限速時各自計時，共用頻寬時所有請求共用時槽。每個案例從提交到完成快照計時，成品另驗 SHA-256 及回傳的有效資料總量。舊版為 `5f8444f` 配上同一量測入口，新版在工作區有相同的既有 Explorer 改動。每次只跑一個量測程式。

| 條件 | 舊版秒數 | 新版秒數 | 舊版 MiB/s | 新版 MiB/s | 最高 curl 程序數（舊 → 新） | 實際重疊路數（舊 → 新） |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 每路限速，單線 | 8.909 | 9.348 | 3.59 | 3.42 | 1 → 1 | 1 → 1 |
| 每路限速，固定四段 | 2.998 | 3.136 | 10.67 | 10.20 | 4 → 1 | 4 → 4 |
| 共用頻寬，固定四段 | 9.176 | 9.366 | 3.49 | 3.42 | 4 → 1 | 4 → 4 |

三個案例合計，每 100 ms 讀取測試程序的 `TotalProcessorTime` 和 `PeakWorkingSet64`。舊版最後採樣 CPU 3.9375 秒、峰值工作集 88,031,232 bytes。新版 CPU 2.421875 秒、峰值工作集 93,229,056 bytes。採樣包括測試伺服器、引擎及雜湊，排除 curl 子程序及 GUI，亦可能漏掉結束前最後一個採樣間隔。固定四路減少了子程序數量，三個案例的新版完成時間均略長。每項只量度一次，未能判定差異是否穩定。

另以相同限速方法測試 128 MiB，兩次均由引擎依大小分成 64 段。智能上限 1 用 52.790 秒，智能模式用 8.284 秒，最高重疊 32 路，伺服器及程式的觀察一致，輸出 SHA-256 相符。這項量測在修正單段速度顯示及續傳次序前完成，兩個案例均為全新分段下載。數字不能推斷其他網站上限或一般網絡的加速倍率。

```powershell
$common = @('--locked', '--offline', '--ignore-rust-version', '--target', 'x86_64-pc-windows-gnu')
cargo +1.96.1-x86_64-pc-windows-gnu test @common --test adaptive -- --ignored --exact local_throughput --nocapture
cargo +1.96.1-x86_64-pc-windows-gnu test @common --test adaptive -- --ignored --exact smart_vs_one_transfer --nocapture
```

## 參數及限制

- 智能模式每批完成後取樣。初期倍增，收益低於 25% 時縮小至逐路增加。連續兩次未有 5% 收益時偏向較少傳輸，穩定後約 15 秒再試。這些均為啟發式參數，未宣稱為最佳值。
- curl 無法在執行中改寫該批的並行上限。降低目標會先讓已派發的工作完成。新範圍優先由內置 curl 並行處理。部分檔依實際偏移續傳，本機 curl 相容模式保守使用各自的程序。
- 本機傳輸預算按可用邏輯處理器數目乘 32，另受背景程序預算及同站容量限制。65,535 是可接受的設定值，沒有建立數萬條連線。末段交接限定有可靠版本資訊及足夠剩餘資料的情況。
- 網絡識別來自 Windows IPv4 介面表摘要。相同內網位址下的上游變化、純 IPv6 環境或 VPN 路由變化未必能識別。測速歷史只作起始參考，完成前再次核對環境。未測試第三方網站容量。
- 舊版基準的 `resumed_segment_validates_the_adjusted_range_and_completes` 曾等候快照逾時。新版首次完整回歸另發現請求次序不符，修正時保留原測試的五秒期限、請求次序和成品斷言。

## 發行檔與實機交接

| 0.5.0 產物 | SHA-256 |
| --- | --- |
| `CurlDownloader.exe` | `68a7a37a117540aa6e3d4132ed4588bca215c276a945b23eec98ada728cda989` |
| `curl-downloader.xpi` | `d3657f7fd07a4e077042af32a7cc0b6bba45c8f8952856849cdf54627c286111` |

正式 EXE 的最小化啟動測試確認視窗保持隱藏。隔離煙霧測試版另驗證 ping、list_tasks、真實系統匣雙擊、show_window、手動關閉、查詢停止狀態、明確重啟及檔案解鎖。GPU 為 Intel UHD Graphics 770，使用 DX12。測試版未封入上述產物。

Firefox 143.0 使用獨立設定檔，以暫時載入方式測試未簽署 XPI。測試從發行 XPI 建立副本，僅將 `connectNative` 的主機名稱換成隨機名稱，在 HKCU 寫入對應的臨時註冊，指向正式版 EXE 的隔離副本。瀏覽器以真實設定表單提交本機 HTTP 下載，桌面端保持正常身分驗證。智能、智能上限 4 及手動固定 4 均完成 8 MiB、8 段，伺服器各錄到最高 4 路。三個檔案 SHA-256 均為 `56fdbc380d9168573d8269a624e57c8b18af8da21b732cd33f4fb74a0bd5993a`。退出後確認測試註冊、測試目錄及主程式均無殘留。未安裝至日常設定檔，也未進行 Mozilla 簽署或公開發佈。

執行前從系統匣退出日常程式，避免單一主程式鎖衝突。畫面測試另需 Pillow，座標按本機 1180 × 720 的客戶區設定。測試僅在目標屬於隔離程式且位於前景時才按下分頁。

```powershell
$files = @('--exe','dist/release-0.5.0/CurlDownloader.exe','--xpi','dist/release-0.5.0/curl-downloader.xpi')
python scripts/test-firefox-adaptive.py @files --mode smart --screenshot target/release-smart.png --segment-tab 466 169
python scripts/test-firefox-adaptive.py @files --mode fixed --screenshot target/release-fixed.png --segment-tab 466 169
python scripts/test-firefox-adaptive.py @files --mode capped
```

[智能下載中的視窗](adaptive-evidence/smart.png) 顯示目前 2 路、已驗證 1 路。第二批仍在下載，完成並核對回應後才計入已驗證數。[手動固定下載完成的視窗](adaptive-evidence/fixed.png) 顯示目前 0 路、已驗證 4 路。未曾取得單線基準，因此不顯示倍率。

## 回歸及覆核

- `98dbe3c` 乾淨原始碼的 Rust 全套測試通過 209 項，零失敗。預設跳過的五項包括上文另行執行的兩項效能量測，以及未執行的原生資料夾選擇器、視窗幾何及 Explorer 選取三項互動測試。未變更這三個功能。使用 `cargo +1.96.1-x86_64-pc-windows-gnu test @common --no-fail-fast -- --test-threads=1`，其中 `$common` 見上文。
- 另加兩項整合測試並獨立通過。在只有一個 curl 程序的條件下，兩個小檔均早於大檔完成。末段重新分配後暫停、重啟及取消均保留正確狀態，續傳沒有重抓已完成的前綴。使用 `cargo +1.96.1-x86_64-pc-windows-gnu test @common --test adaptive -- tail_handoff_survives small_files_finish --test-threads=1`。
- Rust 格式及 Clippy 全目標檢查通過。Firefox JavaScript 通過 112 項。XPI 封裝驗證通過，另核對 28 個封裝項目與提交版本的內容。Firefox Blob 模擬 Native host 拒絕測試亦通過，此項只驗證回退。
- 回歸涵蓋完整範圍、錯誤版本及同長度替換、257 段續傳、切換模式、503、429、Retry-After、五次斷線重試終點、七日到期、同站容量、私隱瀏覽和 Firefox 授權。單線測速改為按啟動時的檔案長度計算，末段交接時另處理 429 及 503。已驗證重新分配後注入 503 能夠恢復，沒有重現停止舊寫入程序那一刻同時收到限流的競態。
- 未在本機強制破壞內置 curl 或切換實體網絡。相容路徑有本機 curl 可用性檢查，網絡變更的測試證據限於來源及 Proxy 分隔、到期判定，沒有真實切網驗收。
