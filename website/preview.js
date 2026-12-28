// 与 Rune 共用新标签页的布局比例。只有打开站内示例时才加载 WebAssembly。
export function initPreview(loadEngine, renderSample) {
  const root = document.querySelector("#preview");
  if (!root) return;
  const get = name => document.getElementById("preview-" + name);
  const tabs = get("tabs");
  const list = get("list");
  const content = get("content");
  const status = get("status");
  const retry = get("retry");
  const dialog = get("dialog");
  const expand = get("expand");
  const panel = get("panel");
  const pages = new Map();
  const history = ["home"];
  let index = 0;
  let opener;
  let sidebarBeforeExpand;

  const resize = new ResizeObserver(([entry]) => {
    const width = entry.contentRect.width;
    if (width) root.style.setProperty("--scale", width / 1024);
  });
  resize.observe(get("slot"));
  function toggleSidebar() {
    tabs.hidden = !tabs.hidden;
    get("sidebar").setAttribute("aria-expanded", String(!tabs.hidden));
  }
  get("sidebar").onclick = get("toggle").onclick = toggleSidebar;

  // 仅从显式提交进入外部网站，输入时不发送搜索或联想请求。
  for (const form of root.querySelectorAll("form")) {
    const input = form.querySelector("input");
    form.onsubmit = event => {
      event.preventDefault();
      const query = input.value.trim();
      if (!query) return input.focus();
      const name = query.toLowerCase();
      const sample = [...get("samples").querySelectorAll("button")].find(
        button => button.textContent.toLowerCase() === name
      );
      if (sample) return navigate(sample.dataset.page);
      let href = "https://duckduckgo.com/?q=" + encodeURIComponent(query);
      if (/^https?:\/\//i.test(query) || /^[\w-]+(?:\.[\w-]+)+(?:[/:?#]|$)/.test(query)) {
        try {
          const url = new URL(/^https?:\/\//i.test(query) ? query : "https://" + query);
          if (url.protocol === "https:" || url.protocol === "http:") href = url.href;
        } catch { /* 地址不完整时按关键词搜索。 */ }
      }
      window.open(href, "_blank", "noopener,noreferrer");
    };
  }

  for (const link of get("shortcuts").querySelectorAll("a")) {
    const bookmark = link.cloneNode(false);
    bookmark.textContent = link.textContent;
    get("bookmarks").append(bookmark);
  }

  function closeMenu(restoreFocus = false) {
    panel.hidden = true;
    if (restoreFocus) opener?.focus({ preventScroll: true });
  }

  function menu(name, trigger) {
    if (!panel.hidden && opener === trigger) return closeMenu();
    opener = trigger;
    if (name === "history") {
      const recent = get("recent");
      recent.querySelectorAll("button").forEach(button => button.remove());
      for (const key of new Set(history.slice(0, index + 1).reverse())) {
        recent.append(list.querySelector('[data-page="' + key + '"]').cloneNode(true));
      }
      name = "recent";
    }
    for (const section of panel.querySelectorAll(":scope > div")) {
      section.hidden = section !== get(name);
    }
    panel.hidden = false;
    get(name).querySelector("button, a")?.focus({ preventScroll: true });
  }

  document.addEventListener("pointerdown", event => {
    if (!panel.hidden && !panel.contains(event.target) && !opener.contains(event.target)) closeMenu();
  });
  document.addEventListener("keydown", event => {
    if (event.key === "Escape" && !panel.hidden) {
      event.preventDefault();
      closeMenu(true);
    }
  });
  get("dismiss").onclick = () => closeMenu(true);
  get("try").onclick = event => {
    restore();
    menu("samples", event.currentTarget);
  };

  function indicateLoading(busy) {
    status.hidden = false;
    status.setAttribute("aria-busy", String(busy));
    status.querySelector("span").textContent = busy
      ? "Loading Verve Engine…"
      : "Couldn’t load Verve Engine.";
    retry.hidden = busy;
  }

  // 使用画布在窗口内的布局尺寸。外层缩放只改变显示比例，避免缩小时再次排版。
  let active;
  const viewport = new ResizeObserver(entries => {
    for (const { target } of entries) {
      if (target === active?.canvas) active.resize(target.clientWidth, target.clientHeight);
    }
  });

  async function display() {
    viewport.disconnect();
    active = null;
    closeMenu();
    if (dialog.open && !tabs.hidden && getComputedStyle(tabs).position === "absolute") toggleSidebar();
    const key = history[index];
    const split = content.classList.contains("is-split") && key !== "home";
    get("back").disabled = index === 0;
    get("forward").disabled = index === history.length - 1;
    if (!list.querySelector('[data-page="' + key + '"]')) {
      list.append(get("samples").querySelector('[data-page="' + key + '"]').cloneNode(true));
    }
    for (const button of list.querySelectorAll("button")) {
      if (button.dataset.page === key) {
        button.setAttribute("aria-current", "page");
        get("title").textContent = key === "home" ? "New Tab" : button.textContent;
      } else {
        button.removeAttribute("aria-current");
      }
    }
    for (const child of content.children) child.hidden = true;
    get("new").hidden = key !== "home" && !split;
    if (key === "home") {
      get("search").value = "";
      return;
    }

    if (!pages.has(key)) indicateLoading(true);
    try {
      const engine = await loadEngine();
      if (key !== history[index]) return;
      status.hidden = true;
      let page = pages.get(key);
      if (!page) {
        const canvas = document.createElement("canvas");
        canvas.tabIndex = 0;
        canvas.setAttribute("aria-label", get("title").textContent + " in Verve Engine");
        content.append(canvas);
        canvas.width = canvas.clientWidth;
        canvas.height = canvas.clientHeight;
        page = { canvas, ...renderSample(canvas, engine, key) };
        pages.set(key, page);
      }
      active = page;
      page.canvas.hidden = false;
      viewport.observe(page.canvas);
    } catch {
      if (key !== history[index]) return;
      content.querySelector("canvas:not([hidden])")?.remove();
      pages.delete(key);
      indicateLoading(false);
    }
  }

  function setSplit(enabled) {
    content.classList.toggle("is-split", enabled);
    get("split").setAttribute("aria-pressed", String(enabled));
  }

  function navigate(key) {
    if (key === "home") setSplit(false);
    if (key !== history[index]) {
      history.splice(index + 1);
      history.push(key);
      index++;
    }
    display();
  }

  root.addEventListener("click", event => {
    const button = event.target.closest("button");
    if (!button) return;
    if (button.dataset.menu) menu(button.dataset.menu, button);
    if (button.dataset.page) navigate(button.dataset.page);
  });
  retry.onclick = display;
  get("home").onclick = () => navigate("home");
  get("back").onclick = () => { setSplit(false); index--; display(); };
  get("forward").onclick = () => { setSplit(false); index++; display(); };
  get("reload").onclick = () => {
    if (active) active.reload();
    else display();
  };
  get("split").onclick = () => {
    setSplit(!content.classList.contains("is-split"));
    navigate(history[index] === "home" ? "app" : history[index]);
  };

  for (const button of root.querySelectorAll("[data-color]")) {
    button.onclick = () => {
      const palette = getComputedStyle(button);
      for (const prop of ["--tone", "--tint"]) {
        root.style.setProperty(prop, palette.getPropertyValue(prop));
      }
      root.querySelector('[data-color][aria-pressed="true"]').setAttribute("aria-pressed", "false");
      button.setAttribute("aria-pressed", "true");
    };
  }

  const theme = get("theme");
  const system = matchMedia("(prefers-color-scheme: dark)");
  const syncTheme = () => {
    if (!root.style.colorScheme) theme.setAttribute("aria-pressed", String(system.matches));
  };
  syncTheme();
  system.addEventListener("change", syncTheme);
  theme.onclick = () => {
    const dark = theme.getAttribute("aria-pressed") !== "true";
    root.style.colorScheme = dark ? "dark" : "light";
    theme.setAttribute("aria-pressed", String(dark));
  };

  function expandLabel(open) {
    expand.title = open ? "Collapse preview" : "Expand preview";
    expand.setAttribute("aria-label", expand.title);
    expand.setAttribute("aria-expanded", String(open));
  }
  function moveTo(container) {
    resize.disconnect();
    container.append(root);
    resize.observe(container);
  }
  function restore() {
    root.hidden = false;
    get("restore").hidden = true;
  }
  get("restore").onclick = restore;
  get("zoom").onclick = get("little").onclick = expand.onclick = () => {
    if (dialog.open) return dialog.close();
    restore();
    closeMenu();
    moveTo(dialog);
    expandLabel(true);
    sidebarBeforeExpand = tabs.hidden;
    dialog.showModal();
    if (!tabs.hidden && getComputedStyle(tabs).position === "absolute") toggleSidebar();
    expand.focus({ preventScroll: true });
  };
  dialog.onclose = () => {
    if (sidebarBeforeExpand !== tabs.hidden) toggleSidebar();
    moveTo(get("slot"));
    expandLabel(false);
    if (!root.hidden) expand.focus({ preventScroll: true });
  };
  dialog.onclick = event => {
    if (event.target === dialog) dialog.close();
  };
  get("minimize").onclick = get("close").onclick = event => {
    if (dialog.open) return dialog.close();
    closeMenu();
    if (event.currentTarget === get("close")) navigate("home");
    root.hidden = true;
    get("restore").hidden = false;
    get("restore").focus({ preventScroll: true });
  };
}
