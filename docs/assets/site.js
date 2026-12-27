const params = new URLSearchParams(location.search);
const english = params.get('lang') !== 'zh';
if (!english) {
  document.documentElement.lang = 'zh-CN';
  document.title = 'Starshard 3.0.0 — Rust 并发哈希表';
  document.querySelector('meta[name=description]').content = 'Starshard 3.0.0 是支持同步和 Tokio 异步操作的 Rust 并发哈希表，提供在线迁移、过期缓存和可选本地持久化。';
}

async function showStableRelease() {
  const response = await fetch('https://crates.io/api/v1/crates/starshard');
  if (!response.ok) return;
  const data = await response.json();
  const version = data.crate?.max_stable_version;
  if (typeof version !== 'string' || !/^\d+\.\d+\.\d+$/.test(version)) return;

  const link = document.querySelector('#stable-release');
  link.href = `https://github.com/houseme/starshard/blob/${version}/CHANGELOG.md`;
  link.textContent = `v${version} ${english ? 'stable' : '稳定版'} ›`;
}

showStableRelease().catch(() => {
  // Keep the localized crates.io link when the registry is unavailable.
});

const modes = document.querySelectorAll('.modes button');
const panels = document.querySelectorAll('.examples .panel');
const language = document.querySelector('#language');
const guideLanguage = document.querySelector('#guide-language');

function updateLink() {
  const target = new URL(location.href);
  target.searchParams.set('lang', english ? 'zh' : 'en');
  target.searchParams.set('mode', modes[1].getAttribute('aria-pressed') === 'true' ? 'tokio' : 'sync');
  language.href = target.href;
  target.hash = document.querySelector('.topics [aria-current]')?.hash || '#guide';
  guideLanguage.href = target.href;
}

function selectMode(index) {
  modes.forEach((button, i) => button.setAttribute('aria-pressed', i === index));
  panels.forEach(panel => {
    panel.querySelectorAll('pre').forEach((block, i) => block.hidden = i !== index);
  });
}

selectMode(params.get('mode') === 'tokio' ? 1 : 0);
modes.forEach((button, index) => button.onclick = () => {
  selectMode(index);
  updateLink();
});
updateLink();
window.addEventListener('hashchange', updateLink);

for (const panel of document.querySelectorAll('.panel')) {
  const button = panel.querySelector('button');
  const feedback = document.createElement('output');
  button.prepend(feedback);
  const name = panel.querySelector('.label').textContent;
  button.setAttribute('aria-label', (english ? 'Copy ' : '复制 ') + name);
  let timer;
  button.onclick = async () => {
    const block = panel.querySelector('pre:not([hidden])');
    try {
      await navigator.clipboard.writeText(block.textContent);
      feedback.textContent = english ? 'Copied' : '已复制';
    } catch {
      window.getSelection().selectAllChildren(block);
      feedback.textContent = english ? 'Copy selection' : '请手动复制';
    }
    clearTimeout(timer);
    timer = setTimeout(() => feedback.textContent = '', 2000);
  };
}

const topics = document.querySelectorAll('.topics a');
let currentTopic;
function highlightTopic() {
  let active;
  for (const link of topics) {
    if (document.querySelector(link.hash).getBoundingClientRect().top <= 100) active = link;
  }
  if (active === currentTopic) return;
  currentTopic?.removeAttribute('aria-current');
  active?.setAttribute('aria-current', 'location');
  currentTopic = active;
  updateLink();
}
highlightTopic();
window.addEventListener('scroll', highlightTopic, { passive: true });
