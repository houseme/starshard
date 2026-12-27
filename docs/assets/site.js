const params = new URLSearchParams(location.search);
const english = params.get('lang') === 'en';
if (english) {
  document.documentElement.lang = 'en';
  document.title = 'Starshard — Concurrent hash map for Rust';
  document.querySelector('meta[name=description]').content = document.querySelector('.intro p [lang=en]').textContent;
}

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
