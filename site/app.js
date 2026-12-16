"use strict";

const motion = matchMedia("(prefers-reduced-motion: reduce)");
const systemTheme = matchMedia("(prefers-color-scheme: dark)");

function initTheme() {
  const root = document.documentElement;
  const button = document.getElementById("theme-toggle");
  const current = () => root.dataset.theme ?? (systemTheme.matches ? "dark" : "light");

  function sync() {
    button.setAttribute("aria-pressed", String(current() === "dark"));
    for (const meta of document.querySelectorAll('meta[name="theme-color"]')) {
      const dark = root.dataset.theme ? current() === "dark" : meta.media.includes("dark");
      meta.content = dark ? "#090B10" : "#FAFBFD";
    }
  }

  button.addEventListener("click", () => {
    root.dataset.theme = current() === "dark" ? "light" : "dark";
    try {
      localStorage.setItem("winglide-theme", root.dataset.theme);
    } catch {
      // Ignore storage failures in private browsing contexts.
    }
    sync();
  });
  systemTheme.addEventListener("change", sync);
  sync();
}

function initNavigation() {
  const button = document.getElementById("nav-toggle");
  const menu = document.getElementById("primary-nav");
  const isOpen = () => button.getAttribute("aria-expanded") === "true";
  const setOpen = open => button.setAttribute("aria-expanded", String(open));

  button.addEventListener("click", () => setOpen(!isOpen()));
  menu.addEventListener("click", () => setOpen(false));
  document.addEventListener("keydown", event => {
    if (event.key === "Escape" && isOpen()) {
      setOpen(false);
      button.focus();
    }
  });
  for (const type of ["pointerdown", "focusin"]) {
    document.addEventListener(type, event => {
      if (isOpen() && !menu.contains(event.target) && !button.contains(event.target)) setOpen(false);
    });
  }
  matchMedia("(max-width: 768px)").addEventListener("change", () => setOpen(false));
}

function bindTabs(list, activate) {
  const tabs = Array.from(list.querySelectorAll('[role="tab"]'));
  function select(tab, focus = false) {
    for (const item of tabs) {
      const selected = item === tab;
      item.setAttribute("aria-selected", String(selected));
      item.tabIndex = selected ? 0 : -1;
    }
    if (focus) tab.focus();
    activate(tab);
  }

  list.addEventListener("click", event => {
    const tab = event.target.closest('[role="tab"]');
    if (tabs.includes(tab) && tab.tabIndex !== 0) select(tab);
  });
  list.addEventListener("keydown", event => {
    const index = tabs.indexOf(event.target);
    if (index < 0) return;
    let next = index;
    switch (event.key) {
      case "ArrowLeft": next = (index + tabs.length - 1) % tabs.length; break;
      case "ArrowRight": next = (index + 1) % tabs.length; break;
      case "Home": next = 0; break;
      case "End": next = tabs.length - 1; break;
      default: return;
    }
    event.preventDefault();
    if (next !== index) select(tabs[next], true);
  });
  return select;
}

function initDemo() {
  const video = document.getElementById("hero-video");
  const button = document.getElementById("video-toggle");
  const panel = document.getElementById("demo-panel");
  const caption = document.getElementById("demo-caption");
  const status = document.getElementById("video-status");
  const failure = "The demonstration could not be loaded. Press Play to retry.";
  let wantsPlayback = !motion.matches;
  let requestId = 0;

  function sync() {
    const paused = video.paused || video.error !== null;
    button.toggleAttribute("data-paused", paused);
    button.setAttribute("aria-label", paused ? "Play demonstration" : "Pause demonstration");
    if (video.error) status.textContent = failure;
  }

  function pause() {
    requestId++;
    wantsPlayback = false;
    video.pause();
    sync();
  }

  async function playCurrent() {
    const id = ++requestId;
    wantsPlayback = true;
    status.textContent = "";
    if (video.error) video.load();
    try {
      await video.play();
    } catch (error) {
      if (id !== requestId) return;
      pause();
      status.textContent = error.name === "NotAllowedError"
        ? "Playback was blocked. Press Play to start the demonstration." : failure;
    }
  }

  for (const type of ["play", "playing", "pause", "emptied", "error"]) {
    video.addEventListener(type, sync);
  }
  button.addEventListener("click", () => {
    if (video.paused || video.error) playCurrent();
    else pause();
  });
  bindTabs(document.getElementById("demo-tabs"), tab => {
    requestId++;
    video.pause();
    video.poster = tab.dataset.poster;
    video.src = tab.dataset.src;
    caption.textContent = tab.dataset.caption;
    panel.setAttribute("aria-labelledby", tab.id);
    status.textContent = "";
    video.load();
    if (wantsPlayback) playCurrent();
  });
  motion.addEventListener("change", () => {
    if (motion.matches) pause();
  });
  video.muted = true;
  if (wantsPlayback) playCurrent();
  else pause();
}

function initInstall() {
  const panels = document.querySelectorAll('#install [role="tabpanel"]');
  return bindTabs(document.getElementById("install-tabs"), tab => {
    const selected = tab.getAttribute("aria-controls");
    for (const panel of panels) panel.hidden = panel.id !== selected;
  });
}

function initCopyButtons(selectInstall) {
  const live = document.getElementById("copy-live");

  function revealManualCopy(source, label) {
    const panel = source.closest('[role="tabpanel"]');
    if (panel.hidden) selectInstall(document.getElementById(panel.getAttribute("aria-labelledby")));
    source.parentElement.focus();
    source.scrollIntoView({ block: "center", inline: "start" });
    const range = document.createRange();
    range.selectNodeContents(source);
    const selection = window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    label.textContent = "Press Ctrl+C";
    if (live) live.textContent = "Clipboard unavailable. Text selected; press Ctrl+C to copy.";
  }

  for (const button of document.querySelectorAll("[data-copy]")) {
    const source = document.getElementById(button.dataset.copy);
    const icon = button.querySelector("use");
    const label = button.querySelector("[data-copy-label]");
    const original = label.textContent;
    let timer = null;
    let requestId = 0;

    function reset() {
      label.textContent = original;
      icon.setAttribute("href", "#copy");
    }

    button.addEventListener("click", async () => {
      const id = ++requestId;
      clearTimeout(timer);
      reset();
      try {
        await navigator.clipboard.writeText(source.textContent);
      } catch {
        if (id === requestId) {
          revealManualCopy(source, label);
          timer = setTimeout(reset, 2600);
        }
        return;
      }
      if (id !== requestId) return;
      icon.setAttribute("href", "#check");
      label.textContent = "Copied";
      if (live) live.textContent = "Copied to clipboard.";
      timer = setTimeout(reset, 1600);
    });
  }
}

function initOrb() {
  const preview = document.getElementById("orb-preview");
  const button = document.getElementById("orb-trigger");
  const status = document.getElementById("orb-status");
  const labels = {
    idle: "Idle · Hidden at rest",
    listening: "Listening... (Hold Alt+Q)",
    locked: "Locked · Tap to send · Esc cancels",
    routing: "Routing to Brain ▸ Auto"
  };
  const threshold = 280;
  let state = "idle";
  let owner = null;
  let pressedAt = 0;
  let routeTimer = null;

  function render(next) {
    state = preview.dataset.state = next;
    status.textContent = labels[next];
    button.setAttribute("aria-pressed", String(next === "listening" || next === "locked"));
  }

  function cancel() {
    clearTimeout(routeTimer);
    routeTimer = null;
    owner = null;
    pressedAt = 0;
    if (state !== "idle") render("idle");
  }

  function route() {
    owner = null;
    clearTimeout(routeTimer);
    render("routing");
    routeTimer = setTimeout(cancel, 1400);
  }

  function press(input) {
    if (owner !== null || state === "routing") return;
    if (state === "locked") return route();
    owner = input;
    pressedAt = performance.now();
    render("listening");
  }

  function release(input) {
    if (owner !== input || state !== "listening") return;
    const elapsed = performance.now() - pressedAt;
    owner = null;
    if (elapsed >= threshold) route();
    else render("locked");
  }

  button.addEventListener("pointerdown", event => {
    if (!event.isPrimary || event.button !== 0 || owner !== null) return;
    button.setPointerCapture(event.pointerId);
    press(event.pointerId);
  });
  button.addEventListener("pointerup", event => release(event.pointerId));
  for (const type of ["pointercancel", "lostpointercapture"]) {
    button.addEventListener(type, event => {
      if (owner === event.pointerId) cancel();
    });
  }
  button.addEventListener("keydown", event => {
    if (event.key === "Enter" && event.repeat) event.preventDefault();
    if (event.key !== " ") return;
    event.preventDefault();
    if (!event.repeat) press("space");
  });
  button.addEventListener("keyup", event => {
    if (event.key !== " ") return;
    event.preventDefault();
    release("space");
  });
  button.addEventListener("click", event => {
    if (event.detail !== 0) return;
    press("tap");
    release("tap");
  });
  document.addEventListener("keydown", event => {
    if (event.key === "Escape") cancel();
  });
  button.addEventListener("blur", () => {
    if (owner === "space") cancel();
  });
  window.addEventListener("blur", cancel);
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) cancel();
  });
}

function initModeMedia() {
  const button = document.getElementById("media-toggle");
  const grid = document.querySelector(".mode-grid");
  let visible = !motion.matches;
  function show(next) {
    visible = next;
    button.setAttribute("aria-expanded", String(visible));
    button.textContent = visible ? "Hide animated previews" : "Show animated previews";
    grid.toggleAttribute("data-visible", visible);
    for (const image of grid.querySelectorAll("img")) image.hidden = !visible;
  }
  button.addEventListener("click", () => show(!visible));
  motion.addEventListener("change", () => show(!motion.matches));
  show(visible);
}

initTheme();
initNavigation();
initDemo();
initCopyButtons(initInstall());
initOrb();
initModeMedia();
