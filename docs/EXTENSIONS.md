# 自定義層：外掛接口（實驗）

OwnVoice Meet 從 0.6.0 起提供一個接口，讓你在 app 上面加自己的一層：一個資料夾裡的網頁，app 把它開成一個視窗。這個網頁收得到字幕，可以用你在設定裡選的模型，也可以存自己的檔案。app 本身不附任何外掛。

**這是實驗中的功能。** 下面寫的指令、事件和檔案位置之後都可能改，改了會寫在[變更紀錄](../CHANGELOG.md)。

## 五分鐘試一次

1. 打開設定，拉到「外掛（實驗）」，按「開啟外掛資料夾」。
2. 把這個 repo 的 [`examples/extensions/hello`](../examples/extensions/hello) 整個資料夾複製進去。
3. 關掉設定再打開，清單裡會出現 Hello，把它勾起來。
4. 字幕視窗的工具列多了一顆 Hello 按鈕，按下去就開視窗。按 Demo 或開始聽，講完的字幕會列在裡面。

外掛資料夾的位置：

| 系統 | 位置 |
| --- | --- |
| Windows（安裝版與免安裝版） | `%APPDATA%\io.github.zaious.ownvoice-meet\extensions\` |
| macOS | `~/Library/Application Support/io.github.zaious.ownvoice-meet/extensions/` |

用「開啟外掛資料夾」按鈕最不會錯。

## 一個外掛長什麼樣子

```
extensions/
  hello/              資料夾名稱就是外掛的 id
    index.html        一定要有
    extension.json    可以沒有
    main.js、style.css、圖片…
```

- id 與檔名只能用英文字母、數字、`.`、`_`、`-`，最長 64 個字，不能以 `.` 開頭。
- 頁面只能載入自己資料夾裡的檔案。`<script>` 要寫成獨立的 `.js` 檔，不能寫在 HTML 裡面；`<style>` 可以寫在 HTML 裡。
- 頁面自己不能連網路。要連外，用下面的 `ext_fetch`。
- 設定裡勾了「分享螢幕、錄影與截圖時隱藏」的話，外掛視窗和回覆、講稿視窗一樣不會被錄進去。

`extension.json` 的欄位都可以省略：

```json
{
  "title": "顯示在按鈕和視窗標題上的名稱",
  "description": "顯示在設定清單裡的一句話",
  "window": { "width": 520, "height": 720, "alwaysOnTop": true, "transparent": false },
  "connect": ["api.example.com"]
}
```

## 頁面裡怎麼跟 app 講話

app 會在頁面裡放好 `window.__TAURI__`：

```js
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
```

### 收字幕

```js
listen('caption', (e) => {
  const c = e.payload; // { id, en, zh, final, speaker?, who? }
  if (c.final) console.log(c.en, c.zh);
});
```

同一句字幕在辨識和翻譯的過程中會送很多次，`id` 相同；`final` 為 `true` 表示這句講完了，之後還可能再送一次補上中文或講者。`en` 是聽到的原文（不一定是英文），`zh` 是中文意思。

其他事件：`captions-clear`（字幕被清空）、`caption-remove`（內容是被拿掉那句的 id）、`listening`（`true` 或 `false`，開始或停止聽）、`segment`（目前的分段，`{ index, name, recording, dir }` 或 `null`）、`summary`（即時摘要更新，`{ text, updated, lines, working, error }`）。

### 問模型

```js
const a = await invoke('ext_ask', {
  system: '給模型的指示',
  user: '這次的內容',
  effort: 'low',   // 可省略：low、medium、high
  taiwan: true,    // 可省略：把回答轉成臺灣的繁體中文
});
// a = { text, model, ms, input, cached, output }
```

用的是設定裡「翻」選的那個模型，一次一問一答，用量記在設定的用量表裡。

### 存自己的檔案

```js
await invoke('ext_data_write', { file: 'notes.txt', text: '…' });
await invoke('ext_data_write', { file: 'log.jsonl', text: '{"a":1}\n', append: true });
const text = await invoke('ext_data_read', { file: 'notes.txt' }); // 沒有這個檔案時是 null
```

檔案在設定資料夾的 `extension-data/<id>/` 底下，每個外掛只讀寫得到自己的。只收文字，一個檔案最大 4 MB。

### 連到外面

```js
const r = await invoke('ext_fetch', {
  url: 'https://api.example.com/v1/things',
  method: 'POST',                                   // 可省略，預設 GET
  headers: { 'content-type': 'application/json' },  // 可省略
  body: JSON.stringify({ q: 'hello' }),             // 可省略
});
// r = { status, body }，body 是文字
```

- 只能用 `https`，而且主機要列在 `extension.json` 的 `connect` 裡。
- 要用設定裡存的 key 時，標頭的值寫 `{key:anthropic}`、`{key:openai}` 或 `{key:gemini}`，app 送出前才換成真的 key，頁面拿不到 key。key 只會送到它自己那家的 API 主機（`api.anthropic.com`、`api.openai.com`、`generativelanguage.googleapis.com`），寫到別的主機會被拒絕。
- 這樣送出的請求不會記在用量表裡。

### 用瀏覽器開網址

```js
await invoke('ext_open_url', { url: 'https://example.com/' });
```

## 安全

外掛看得到你的字幕，可以用你的 key 問模型，也可以把內容送到它 `connect` 列出的主機。它拿到的信任和 app 本身一樣，所以只放你自己寫的、或你看過內容的東西。不勾選的外掛不會被載入。

## 已知的限制

- 只在 Windows 上實測過；Mac 版還沒試。
- 沒有外掛商店，也沒有自動更新：外掛就是你放進資料夾的檔案。
- 改了外掛的檔案，關掉外掛視窗再打開就會用新的。
