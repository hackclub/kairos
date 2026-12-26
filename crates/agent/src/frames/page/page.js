"use strict";

// kairosd reads up to 64 KB of a request, about 970 pictures.
const MOVE_AT_ONCE = 500;

const $ = (id) => document.getElementById(id);
const picked = new Set();
let shown = null;
let open = -1;
let timer = null;

async function call(path, body) {
  const init = body ? { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) } : {};
  const res = await fetch(path, init);
  if (!res.ok) throw new Error((await res.json().catch(() => ({}))).error || res.statusText);
  return res.json();
}

function el(tag, attrs = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") e.className = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v);
  }
  for (const k of kids) e.append(k);
  return e;
}

const clock = (ts, seconds) => new Date(ts * 1000).toLocaleTimeString([], { hour: "numeric", minute: "2-digit", ...(seconds ? { second: "2-digit" } : {}) });
const plural = (n, one, many) => n + " " + (n === 1 ? one : many);
const local = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;

function dayName(day) {
  const today = new Date();
  const yesterday = new Date(today.getFullYear(), today.getMonth(), today.getDate() - 1);
  if (day === local(today)) return "Today";
  if (day === local(yesterday)) return "Yesterday";
  const [y, m, d] = day.split("-").map(Number);
  return new Date(y, m - 1, d).toLocaleDateString([], { weekday: "short", month: "short", day: "numeric" });
}

async function loadDays() {
  const days = await call("days");
  $("days").replaceChildren(...days.map((d) => el("button", { type: "button", class: "px", "data-day": d.day, onclick: () => showDay(d.day) }, dayName(d.day), el("span", {}, String(d.pictures)))));
  if (days.length) await showDay(days[0].day);
  else $("empty").hidden = false;
}

async function showDay(day) {
  for (const b of $("days").children) b.setAttribute("aria-current", String(b.dataset.day === day));
  shown = await call("day/" + day);
  picked.clear();
  render();
}

// Frames next to each other of the same app and project, at most a few minutes apart, make a run.
function runs(frames) {
  const out = [];
  for (const f of frames) {
    const last = out[out.length - 1];
    const prev = last && last.frames[last.frames.length - 1];
    if (last && last.app === f.app && last.project === f.project && f.ts - prev.ts <= 300) last.frames.push(f);
    else out.push({ app: f.app, project: f.project, shared: f.shared, frames: [f] });
  }
  return out;
}

const withPicture = () => (shown ? shown.frames.filter((f) => f.picture) : []);

function render() {
  const frames = shown ? shown.frames : [];
  const pics = withPicture();
  $("empty").hidden = frames.length > 0;
  $("stats").hidden = frames.length === 0;
  $("dayacts").hidden = pics.length === 0;
  $("n-pics").textContent = pics.length;
  $("n-apps").textContent = new Set(frames.map((f) => f.app)).size;
  $("n-shared").textContent = pics.filter((f) => f.shared).length;
  const chosen = $("project").value, typing = !!$("other-option")?.selected;
  $("project").replaceChildren(el("option", { value: "" }, "Pick a project"),
    ...(shown ? shown.projects : []).map((p) => el("option", { value: p }, p)),
    el("option", { value: "", id: "other-option" }, "Other…"));
  if (typing) $("other-option").selected = true;
  else if (chosen && shown && shown.projects.includes(chosen)) $("project").value = chosen;
  $("other").hidden = !$("other-option").selected;
  $("frames").replaceChildren(...runs(frames).map((r) => {
    const first = r.frames[0].ts, last = r.frames[r.frames.length - 1].ts;
    const n = r.frames.filter((f) => f.picture).length;
    const head = el("div", { class: "runhead" }, el("h2", {}, r.app),
      r.project ? el("span", { class: "chip px" }, r.project) : el("span", { class: "chip none px" }, "No project"));
    if (r.shared) head.append(el("span", { class: "chip shared px" }, "Shared"));
    head.append(el("span", { class: "when" }, (first === last ? clock(first) : clock(first) + " to " + clock(last)) + " · " + plural(n, "picture", "pictures")));
    return el("section", { class: "run card px" }, head, el("div", { class: "strip" }, ...r.frames.map(card)));
  }));
  tools();
}

function card(f) {
  const meta = el("div", { class: "meta" }, el("span", {}, clock(f.ts, true)));
  if (!f.picture) return el("div", { class: "frame px" }, el("div", { class: "still" }, "Nothing changed"), meta);
  const box = el("input", { type: "checkbox", "aria-label": "Pick the picture from " + clock(f.ts, true) });
  box.checked = picked.has(f.picture);
  const c = el("label", { class: "frame px" + (box.checked ? " picked" : "") },
    box, el("span", { class: "pick", "aria-hidden": "true" }, el("span")),
    el("img", { src: `pic/${shown.day}/${f.picture}.jpg`, loading: "lazy", alt: "" }), meta);
  box.addEventListener("change", () => {
    if (box.checked) picked.add(f.picture);
    else picked.delete(f.picture);
    c.classList.toggle("picked", box.checked);
    tools();
  });
  return c;
}

function tools() {
  $("tools").hidden = picked.size === 0;
  $("frames").classList.toggle("picking", picked.size > 0);
  $("picked").textContent = plural(picked.size, "picture", "pictures") + " picked";
}

function watch() {
  open = 0;
  draw();
  $("viewer").showModal();
  play();
}

function play() {
  clearInterval(timer);
  if (open >= withPicture().length - 1) open = 0;
  draw();
  $("playing").textContent = "Pause";
  timer = setInterval(() => {
    if (!$("big").complete) return;
    if (open < withPicture().length - 1) {
      open += 1;
      draw();
    } else pause();
  }, 300);
}

function pause() {
  clearInterval(timer);
  timer = null;
  $("playing").textContent = "Play";
}

function draw() {
  const list = withPicture();
  const f = list[open];
  const img = $("big");
  img.src = `pic/${shown.day}/${f.picture}.jpg`;
  $("vwhen").textContent = `${dayName(shown.day)}, ${clock(f.ts, true)} · ${f.app}`;
  const facts = [["Project", f.project || "none"]];
  if (f.front != null) facts.push(["In front", Math.round(f.front) + " s"]);
  if (f.change != null) facts.push(["Changed", Math.round(f.change * 100) + "%"]);
  if (f.shared) facts.push(["Shared", "yes"]);
  $("facts").replaceChildren(...facts.map(([k, v]) => el("li", {}, k + " ", el("b", {}, v))));
  $("prev").disabled = open === 0;
  $("next").disabled = open === list.length - 1;
  $("scrub").max = String(list.length - 1);
  $("scrub").value = String(open);
  $("vpos").textContent = `${open + 1} of ${list.length}`;
}

function step(by) {
  pause();
  const list = withPicture();
  if (open + by >= 0 && open + by < list.length) {
    open += by;
    draw();
  }
}

$("prev").addEventListener("click", () => step(-1));
$("next").addEventListener("click", () => step(1));
$("viewer").addEventListener("keydown", (e) => {
  if (e.key === "ArrowLeft") step(-1);
  if (e.key === "ArrowRight") step(1);
  if (e.key === " " && e.target.tagName !== "BUTTON") {
    e.preventDefault();
    timer ? pause() : play();
  }
});
$("viewer").addEventListener("close", pause);
$("close").addEventListener("click", () => $("viewer").close());
$("watch").addEventListener("click", watch);
$("playing").addEventListener("click", () => (timer ? pause() : play()));
$("scrub").addEventListener("input", () => {
  pause();
  open = Number($("scrub").value);
  draw();
});
$("delete").addEventListener("click", async () => {
  pause();
  const f = withPicture()[open];
  if (!f || !confirm("Delete this picture?")) return;
  try {
    await call("delete", { day: shown.day, picture: f.picture });
    await showDay(shown.day);
    const left = withPicture().length;
    if (!left) return $("viewer").close();
    open = Math.min(open, left - 1);
    draw();
  } catch (e) {
    alert("Couldn't delete it: " + e.message);
  }
});
$("all").addEventListener("click", () => {
  for (const f of withPicture()) picked.add(f.picture);
  render();
});
$("clear").addEventListener("click", () => { picked.clear(); render(); });
$("remove").addEventListener("click", async () => {
  const pictures = [...picked];
  if (!confirm(`Delete ${plural(pictures.length, "picture", "pictures")}?`)) return;
  try {
    for (const picture of pictures) await call("delete", { day: shown.day, picture });
  } catch (e) {
    alert("Couldn't delete them: " + e.message);
  }
  await showDay(shown.day);
});
$("project").addEventListener("change", () => {
  $("project").setCustomValidity("");
  $("other").hidden = !$("other-option").selected;
  if (!$("other").hidden) $("other").focus();
});
$("other").addEventListener("input", () => $("other").setCustomValidity(""));
$("put").addEventListener("click", async () => {
  const typing = $("other-option").selected;
  const box = typing ? $("other") : $("project");
  const project = box.value.trim();
  if (!project) {
    box.setCustomValidity(typing ? "Type a project name first." : "Pick a project first.");
    return box.reportValidity();
  }
  try {
    const { day } = shown;
    const pictures = [...picked];
    for (let i = 0; i < pictures.length; i += MOVE_AT_ONCE) {
      await call("project", { day, pictures: pictures.slice(i, i + MOVE_AT_ONCE), project });
    }
    $("project").value = "";
    $("other").value = "";
    await showDay(shown.day);
  } catch (e) {
    alert("Couldn't put them in " + project + ": " + e.message);
  }
});

async function loadSkipped() {
  const { file } = await call("skipped");
  $("skipped").hidden = !file;
  if (file) $("skipped").textContent = `No frames of ${file}: a file with the same name is in a folder you excluded.`;
}

const tellSkipped = () => loadSkipped().catch(() => {});
tellSkipped();
setInterval(tellSkipped, 30000);
document.addEventListener("visibilitychange", tellSkipped);

loadDays().catch((e) => {
  $("empty").hidden = false;
  $("empty-text").textContent = "Couldn't load your frames: " + e.message;
});
