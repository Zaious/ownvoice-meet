// A small extension: lists the finished caption lines, asks the chosen model one question about
// them, and keeps them in a text file. See docs/EXTENSIONS.md.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const lines = new Map(); // caption id -> { en, zh, speaker }
const list = document.querySelector('#lines');
const answer = document.querySelector('#answer');

function show() {
  list.replaceChildren(
    ...[...lines.values()].slice(-30).map((l) => {
      const li = document.createElement('li');
      li.textContent = (l.speaker ? `${l.speaker}：` : '') + l.en;
      const zh = document.createElement('small');
      zh.textContent = l.zh;
      li.append(zh);
      return li;
    }),
  );
}

// A caption arrives many times while it is being heard and translated; `final` marks a finished line.
listen('caption', (e) => {
  const c = e.payload;
  if (!c.final || !c.en) return;
  lines.set(c.id, { en: c.en, zh: c.zh, speaker: c.speaker ?? '' });
  show();
});

document.querySelector('#ask').addEventListener('click', async () => {
  const text = [...lines.values()].slice(-20).map((l) => l.en).join('\n');
  if (!text) return void (answer.textContent = '還沒有字幕。');
  answer.textContent = '…';
  try {
    const a = await invoke('ext_ask', {
      system: '你會收到一段會議的逐字稿。用一句繁體中文說明目前在講什麼，只寫那一句。',
      user: text,
      effort: 'low',
      taiwan: true,
    });
    answer.textContent = `${a.text}\n（${a.model}，${a.ms} ms）`;
  } catch (err) {
    answer.textContent = String(err);
  }
});

document.querySelector('#save').addEventListener('click', async () => {
  const text = [...lines.values()].map((l) => `${l.en}\n${l.zh}\n`).join('\n');
  try {
    await invoke('ext_data_write', { file: 'lines.txt', text });
    answer.textContent = '已存到 extension-data/hello/lines.txt';
  } catch (err) {
    answer.textContent = String(err);
  }
});
