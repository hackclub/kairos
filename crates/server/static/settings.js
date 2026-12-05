(() => {
  const box = document.getElementById('badgeform');
  if (!box) return;
  const md = document.getElementById('badgemd');
  const pick = (name) => box.querySelector(`[name=${name}]`).value;
  const draw = () => {
    const project = pick('project');
    const range = pick('range');
    const q = new URLSearchParams();
    if (project) q.set('project', project);
    if (range !== 'all') q.set('range', range);
    const query = q.toString() ? `?${q}` : '';
    const page = project ? `${box.dataset.url}/p/${project.split('/').map(encodeURIComponent).join('/')}` : box.dataset.url;
    md.value = `[![Kairos](${box.dataset.url}/badge.svg${query})](${page})`;
    document.getElementById('badgeimg').src = box.dataset.src + query;
  };
  box.addEventListener('change', draw);
  md.addEventListener('focus', () => md.select());
  draw();
})();

(() => {
  const select = document.getElementById('timezone');
  if (!select) return;

  let zone;
  try {
    zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  } catch {
    return;
  }
  if (!zone || select.dataset.current !== 'UTC' || zone === 'UTC') return;

  const index = [...select.options].findIndex((option) => option.value === zone);
  if (index === -1) return;
  select.selectedIndex = index;
  document.getElementById('tzdetected').textContent = zone;
  document.getElementById('tznote').hidden = false;
})();
