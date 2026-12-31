# Curl Downloader

[English](README.md) | **繁體中文**

Curl Downloader 是一個 Windows portable 下載器，使用內置或 PATH 中可用的 curl，支援多段下載、續傳、Proxy 及任務狀態管理。發行目錄只包含一份 `CurlDownloader.exe`；Firefox Native Messaging host 由同一份 EXE 以 stdio 模式執行，不會另帶 helper EXE。

## 智能下載與網站管理

桌面和 Firefox 新任務預設使用「智能」，由一路連續下載起步。程式直接用檔案資料測速，快完成時維持單線，剩餘時間充足、來源可驗證且加線有收益時才逐步增加並行下載數。「已驗證」只代表本次觀察到的有效並行數。網站、檔案大小及本機資源都會影響實際數量。

「分段設定」提供「智能＋指定上限」、「手動固定」及「單線下載」。數值設定接受 1 至 65,535。新任務選單線或指定 1 路，正常只需一次內容請求，另計探測及跳轉。已有多段進度時改用單線，程式會依次補齊缺口。來源版本無法核對時會保留進度，等你確認是否重抓。

在「網站管理」按網域設定模式及每秒請求上限。Firefox 套用網站規則後可只修改今次下載。清除七日測速歷史會保留規則及有效等候期限。Firefox 私隱瀏覽的測速及限流紀錄只存於記憶體。

HTTP 429 或 503 會暫停同站新請求。暫時錯誤最多自動重試八次，依次等候 2、4、8、16、32 秒及 2、5、15 分鐘。網站要求更長等候時會延後，一般下載重啟後只等餘下時間。在「分段設定」可檢視流量及複製已移除網址和憑證的診斷資訊。

升級前從系統匣退出程式，備份並保留原有資料及部分檔。同時更新 EXE 和 XPI，執行新版一次以更新 Native host 註冊。舊版未必能正確讀取新版任務格式。詳見 [Windows 驗收紀錄](docs/adaptive-validation.md)。

## 0.4.1 版本

- 修正 Cookie 或授權標頭超過 8 KiB 時，Firefox 重複下載被 `invalid_request_context` 拒絕的問題。保留完整標頭，仍維持請求資料總額 48 KiB 限制。
- 缺少 Firefox 容器 ID 時保留 `null`；交接失敗會顯示固定的驗證原因，不包含憑證內容。
- 新增本機 HTTP Proxy 連續下載測試，驗證最高 40 KiB Cookie 完整傳送及加密授權恢復。

主程式及 `curl-downloader.xpi` 均需更新至 0.4.1。先從系統匣關閉舊程式，再於原目錄替換 EXE，保留既有資料及下載部分檔。啟動新版一次以更新 Native Messaging 註冊，再重新整理 ChatGPT 分頁。狀態格式及 Native Messaging 欄位名稱維持與 0.4.0 相容。

## 0.4.0 版本

相較 0.3.0 的更新：

- Firefox 可將支援的 ChatGPT Blob 下載連同確切 HTTP 請求及授權交給 Curl Downloader；不支援的 Blob 仍保留 Firefox 備援下載。
- Cookie 查詢依據下載網址及 Firefox 容器；Native 交接錯誤會保留在設定頁，連續下載及備援恢復亦會保留任務狀態。
- 分段合併與 Explorer 操作在背景執行；續傳會驗證要求的位元組範圍，來源或分段數變更時清除不相容的部分檔。
- 受保護網址的查詢憑證會加密保存供重啟恢復，完成或取消後清除；任務詳情保留分段時間，並支援複製完整路徑及網址。
- 從 Firefox 建立任務後，主視窗維持原本隱藏狀態。資料夾選取視窗隸屬於發起操作時的前景視窗，可顯示在 Firefox 上方，亦不會還原 Curl Downloader。
- Explorer 位置操作會選取任務檔案並保留既有視窗布局；啟動時優先使用相容核顯，且不覆寫無法讀取的狀態檔。

### 從 0.3.0 升級

先從系統匣選單關閉 Curl Downloader，在原目錄替換 `CurlDownloader.exe`，並將 `curl-downloader.xpi` 更新至 0.4.0。保留既有 `data` 目錄、狀態檔及下載部分檔；啟動新版 EXE 一次以更新 Native Messaging 註冊，再重新整理 ChatGPT 分頁以載入新的 Blob 攔截程式。舊任務紀錄仍可讀取，舊版本缺少的時間資料會顯示「未記錄」。

## Build

使用 Rust 1.97.1 建立 MSVC 版本：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
```

沒有 Visual Studio linker 時可使用 GNU fallback：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\build-release-gnu.ps1
```

成功後 `dist\` 會驗證並只輸出 `CurlDownloader.exe`。建置時會把 `assets\curl-downloader.ico` 嵌入 EXE，系統匣及 EXE 使用相同 Cyberpunk 圖示。

## Use

輸入 HTTP/HTTPS URL 後建立任務，在任務設定中確認檔名、Windows 絕對下載目錄、下載模式及 Proxy，再開始下載。任務卡會顯示進度、速度、ETA、狀態及錯誤；完成任務可開啟檔案或資料夾。程式最小化時會留在 Windows 系統匣，雙擊系統匣 Cyber 圖示可還原視窗。

Windows 下載只會在背景啟動隱藏的 curl 子程序，不會顯示 CMD 視窗。

分段整合與開啟資料夾在背景執行，期間仍可新增或操作其他任務。暫停後更改來源或目的地時，無法安全沿用的部分檔會清除並重新下載，避免混入舊來源或錯誤範圍的內容。完成的選取任務會在移至完成區後自動捲動顯示一次。

Windows 以 DirectX 12 明確優先選用可呈現視窗的核顯；無相容核顯時才改用其他可用裝置。若狀態檔不可讀，程式會停止啟動並顯示錯誤，保留原有資料。

受保護網址的查詢憑證只保留於加密授權資料；任務紀錄中的網址會遮蔽查詢參數，重啟時再從加密資料還原，完成或取消後清除授權資料。

### 任務詳情與分段歷史

任務詳情只保留兩個真正頁籤：「任務總覽」及「分段設定」。網址、檔名及完整儲存路徑會自動換行，並可直接選取及複製，不會以省略號截斷。已完成任務仍會顯示每一段的位元組範圍、大小、已下載量、狀態、開始及完成時間、實際下載時間和平均速度；這些資料在重啟程式後仍保留。舊版本紀錄沒有的時間資料會顯示「未記錄」，不會自行估算。

從插件或主程式按「開啟檔案／開啟資料夾」時，程式會先重用相同的 Explorer 位置，再用 Windows Shell 開啟目標，並嘗試把實際目標視窗帶到最前。Windows 拒絕切換前景時，目標會閃爍提示，插件收到固定的 target_not_foreground 錯誤；Curl Downloader 自己的 GUI 不會因此被還原。

這些功能全部在同一份 CurlDownloader.exe 內執行，不使用 PowerShell、CMD、helper EXE、程序注入或遠端執行緒。Proxy 密碼只存在本次工作流程的記憶體及 pipe，不會寫入 `state.json` 或 extension storage。

「開啟位置」會開啟所在資料夾並選取該任務的檔案；檔案尚未完成或已移除時只開啟資料夾。即使資料夾已經開啟，仍會更新選取的檔案。開啟位置會保留既有檔案總管的大小、位置及內部鍵盤焦點。只還原已最小化的視窗，原本最大化的視窗會以最大化狀態還原；切換前景使用一般啟用要求，不合併 Explorer 的輸入佇列或強制把鍵盤焦點放到視窗框架。

## Firefox extension

Firefox extension 會攔截 HTTP/HTTPS 下載，先取消並清理原生下載項目（避免原生下載視窗遮擋設定頁），再開啟設定頁。設定頁可調整下載名稱、Windows 絕對目錄、Proxy 類型／主機／連接埠／帳號及本次密碼；同名檔案出現時可直接選擇「覆蓋」或「取消任務」，覆蓋只會在新檔案完整下載並驗證後替換舊檔。「使用 Firefox」會重新建立 Firefox 下載，「取消」會清理該項目。

### 程式生命週期

ChatGPT 的 `blob:` 下載會在網頁內、Firefox 寫入檔案之前攔截。成功的 `Response.blob()` 若能對應到同一分頁及 frame 的確切 HTTP GET 請求，便可把原網址及捕捉到的授權交給 Curl Downloader。網頁自行產生的 Blob 或無法確認的請求仍會顯示選框，但停用 Curl 提交並保留「使用 Firefox」。作出選擇前，請保留原 ChatGPT 分頁；更新 XPI 後須重新整理 ChatGPT 頁面，讓新的網頁攔截程式載入。

`python scripts/test-firefox-blob-download.py` 使用隔離的無頭 Firefox，驗證選框及 Firefox 回復下載的檔案內容。需要 Firefox 與 OpenSSL；本機 TLS 測試頁及測試專用 Native Messaging 替身不會使用您的瀏覽器設定或啟動桌面程式。

Native 交接失敗時，設定頁會保留錯誤代碼供診斷；確認 Firefox 備援成功後才顯示已恢復，並停用重複提交。關閉此頁後，可在來源頁重新按下載。測試腳本加上 --reject-native 可驗證交接被拒及後續連續下載；--probe-native 則只讀取已註冊 Native host 狀態，不啟動 GUI 或提交任務。

需要登入的下載會沿用 Firefox 實際送出的授權標頭；缺少 Cookie 時，插件只查詢下載網址及原容器的未分割 Cookie。更新插件時須允許新增的 Cookie 權限。分割 Cookie 或第一方隔離依賴 Firefox 捕捉到的實際請求；過期的授權可在 Firefox 重新授權。網站若要求瀏覽器專用驗證，仍可能需要使用 Firefox 完成下載。

插件第一次需要主程式時，會啟動同一份 `CurlDownloader.exe`，以最小化及系統匣常駐方式運行；整個系統只維持一個 Curl Downloader 主程序。

- 最小化或按主視窗的一般關閉按鈕：只會隱藏到系統匣，下載及 Native Messaging 背景控制器繼續運作。
- 雙擊系統匣圖示：還原並把現有 GUI 帶到最前面，不會建立第二份 EXE。
- 系統匣右鍵選擇「關閉」：先保存下載進度及續傳資料，再終止主程序。
- popup、Badge 及狀態查詢屬於被動操作，不會因手動關閉而自動重啟 EXE。
- 新下載、重試 Native host 或選擇目錄，屬於明確啟動操作，可以重新啟動同一份 EXE；開啟檔案／資料夾及查看任務則保持被動，不會越過手動關閉。
- 手動再次雙擊 EXE：只會顯示已存在的程序，不會多開。

正常使用流程（包括 Portable Firefox ESR）：

1. 首次使用前直接啟動 `CurlDownloader.exe` 一次。GUI 啟動時會自動在 `HKCU\Software\Mozilla\NativeMessagingHosts\curl_downloader` 建立或更新 manifest，`path` 直接指向目前的 `CurlDownloader.exe`；不需要手動開啟 regedit。
2. 在 Firefox `about:addons` 使用「從檔案安裝附加元件」載入 `curl-downloader.xpi`，並按需要允許私人視窗。
3. 若設定頁顯示 Native host 未啟動或尚未註冊，啟動 `CurlDownloader.exe` 後按「重試 Curl Downloader」。

Native Messaging 會在需要時建立一條可重用的 `connectNative` 長連線；有下載或 popup 開啟時快速同步，閒置後自動釋放連線。設定頁首次載入及重新點擊插件圖示會以系統匣模式啟動同一份 EXE。若 GUI 被系統匣右鍵手動關閉，插件會收到「已手動關閉」狀態；目前開啟的 popup 只會保持關閉狀態，關閉 popup 後再次點擊插件才會重新啟動。

插件圖示會顯示 Cyber 進度環及 Badge，例如 `68%/3` 代表三個進行中任務的加權整體進度；總大小未知時顯示 `—/3`。有活動任務時約每 500ms 同步；popup 開啟時約每 200ms 更新，沒有活動任務且 popup 關閉時停止背景同步。

點擊工具列圖示可查看所有進行中任務及最近完成的 10 筆。任務卡支援「開啟檔案」、「開啟資料夾」及點擊任務跳轉到 Curl Downloader 詳細畫面。

Portable Firefox 的 Native host 仍由 Firefox 的 per-user HKCU 發現機制管理，不需要把 manifest 複製到 Portable Firefox 目錄。若 Firefox 先顯示原生儲存位置對話框，請在同一個 Portable Firefox profile 的下載設定中關閉「總是詢問儲存檔案的位置」，或確認 `browser.download.useDownloadDir` 為 `true`。

如需手動修復註冊：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install-firefox-native-host.ps1 `
  -ExecutablePath "$PWD\dist\CurlDownloader.exe"
```

卸載本工具建立的 per-user registry key 及 manifest：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install-firefox-native-host.ps1 `
  -ExecutablePath "$PWD\dist\CurlDownloader.exe" -Uninstall
```

## Portable package

先建立 `dist\CurlDownloader.exe` 及 `dist\curl-downloader.xpi`，再執行：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package-portable.ps1 `
  -OutputDirectory "$PWD\dist\CurlDownloaderPortable"
```

portable 目錄只包含 `CurlDownloader.exe`、`curl-downloader.xpi` 及 `portable.flag`，不會附帶第二個 Native host EXE、註冊腳本或啟動腳本；狀態會保存到 portable 目錄內的 `data\state.json`。雙擊同一份 EXE 即可啟動 GUI／系統匣，GUI 會自動在 HKCU 建立 Native Messaging manifest。Firefox Native Messaging 的 per-user HKCU 發現機制是平台要求；extension 本身不會直接寫 Registry。

## Data locations

- 一般模式：`%APPDATA%\CurlDownloader\state.json`
- Portable 模式：portable 目錄內的 `data\state.json`
- 下載部分檔：目的地內的隱藏 `.curl-downloader` 目錄；任務完成、取消或清除記錄後，若目錄已空會自動移除

## Security software warning

未簽署的新 Windows EXE 可能被企業防毒軟件以「新發現程式」攔截；如需消除提示，請由管理員加入白名單或使用有效程式碼簽署憑證。程式不要求系統管理員權限。
