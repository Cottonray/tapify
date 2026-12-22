// Installed into every document (Page.addScriptToEvaluateOnNewDocument) as window.__tapify.
// Each driver op is one Runtime.evaluate of one of these, with awaitPromise: the waiting
// happens inside the page, not in round trips.
(() => {
  if (window.__tapify) return;
  const norm = (s) => (s || "").replace(/\s+/g, " ").trim();
  const ownText = (el) =>
    el instanceof HTMLInputElement && /^(button|submit|reset)$/i.test(el.type) ? el.value : el.textContent;
  // `now`: on screen this moment (assert · find — what Android and iOS see too). Without it:
  // could the user bring it on screen by scrolling (tapOn · fill, which then scroll it in).
  const visible = (el, now) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && el.checkVisibility({ visibilityProperty: true }) && reachable(el, r, now);
  };

  // Playwright only asks for a box, so a closed drawer pushed off the viewport (fixed + transform),
  // a carousel slide parked beside an overflow:hidden track, or a menu item scrolled 840px up
  // all counted as visible. Walk up the clipping ancestors instead: a clip (hidden · clip) keeps
  // the box inside its own box; a scroll container does too when `now`, otherwise anywhere in its
  // scrollable extent. Last, the page: the viewport when `now` or under a fixed box, otherwise
  // the whole scrollable page. Pure geometry: nothing is scrolled.
  const scrolls = (v) => v === "auto" || v === "scroll";
  const overlaps = (r, top, bottom, left, right) => r.bottom > top && r.top < bottom && r.right > left && r.left < right;
  // `r` is where the box can end up so far: past a clipping ancestor it can only show inside that
  // ancestor's own box, so the next ancestor up checks that.
  function reachable(el, r, now) {
    const root = document.documentElement;
    let fixed = false;
    r = { top: r.top, bottom: r.bottom, left: r.left, right: r.right };
    const range = (ov, start, size, scroll, extent) =>
      ov === "visible" ? [-Infinity, Infinity] : scrolls(ov) && !now ? [start - scroll, start - scroll + extent] : [start, start + size];
    for (let n = el; n && n !== root && n !== document.body; n = n.parentElement) {
      const s = getComputedStyle(n);
      if (n !== el && (s.overflowX !== "visible" || s.overflowY !== "visible")) {
        const p = n.getBoundingClientRect();
        const [top, bottom] = range(s.overflowY, p.top, p.height, n.scrollTop, n.scrollHeight);
        const [left, right] = range(s.overflowX, p.left, p.width, n.scrollLeft, n.scrollWidth);
        if (!overlaps(r, top, bottom, left, right)) return false;
        if (s.overflowY !== "visible") r = scrolls(s.overflowY) && !now ? { ...r, top: p.top, bottom: p.bottom } : { ...r, top: Math.max(r.top, p.top), bottom: Math.min(r.bottom, p.bottom) };
        if (s.overflowX !== "visible") r = scrolls(s.overflowX) && !now ? { ...r, left: p.left, right: p.right } : { ...r, left: Math.max(r.left, p.left), right: Math.min(r.right, p.right) };
      }
      if (s.position === "fixed") { fixed = true; break; }
    }
    return fixed || now
      ? overlaps(r, 0, innerHeight, 0, innerWidth)
      : overlaps(r, -scrollY, root.scrollHeight - scrollY, -scrollX, root.scrollWidth - scrollX);
  }

  // Same rule as Playwright getByText: whitespace-normalized text, exact or case-insensitive
  // substring, innermost element that matches, first visible one in document order.
  function byText(needle, exact, now) {
    const want = exact ? needle : needle.toLowerCase();
    const ok = (t) => (exact ? t === want : t.toLowerCase().includes(want));
    let hit = null;
    // True when `el` or something inside it matches; `hit` is the first visible innermost match.
    const walk = (el) => {
      const t = norm(ownText(el));
      if (!(exact ? t.includes(want) : t.toLowerCase().includes(want))) return false;
      let child = false;
      for (const c of el.children) {
        if (walk(c)) child = true;
        if (hit) return true;
      }
      if (child || !ok(t)) return child;
      if (visible(el, now)) hit = el;
      return true;
    };
    if (document.body) walk(document.body);
    return hit;
  }

  function find(q, now) {
    if (q.selector) {
      for (const el of document.querySelectorAll(q.selector)) if (visible(el, now)) return el;
      return null;
    }
    const text = String(q.text), exact = q.exact !== false;
    return byText(text, exact, now) || byLabel(text, exact, now);
  }

  // An icon has no text, only a name. Android and iOS match that too.
  function byLabel(needle, exact, now) {
    const want = exact ? needle : needle.toLowerCase();
    for (const el of document.querySelectorAll("[aria-label],[alt],[placeholder]"))
      for (const name of ["aria-label", "alt", "placeholder"]) {
        const t = norm(el.getAttribute(name));
        if ((exact ? t === want : t.toLowerCase().includes(want)) && visible(el, now)) return el;
      }
    return null;
  }

  // What a field holds. A select has a value and the label the user sees.
  function held(el) {
    if (el instanceof HTMLSelectElement) return { fieldValue: el.value, fieldLabel: norm(el.selectedOptions[0]?.textContent) };
    return "value" in el && typeof el.value === "string" ? { fieldValue: el.value } : {};
  }

  // A label stands for its field.
  const field = (el) => (el instanceof HTMLLabelElement && el.control) || el;

  function describe(el) {
    const r = el.getBoundingClientRect();
    return {
      text: norm(ownText(el)).slice(0, 100),
      id: el.id || "",
      tag: el.tagName.toLowerCase(),
      bounds: { left: Math.round(r.left), top: Math.round(r.top), right: Math.round(r.right), bottom: Math.round(r.bottom) },
    };
  }

  // Polls every 10 ms until `probe` gives a value or the time is up.
  function until(probe, timeout) {
    const end = performance.now() + timeout;
    return new Promise((resolve) => {
      const tick = () => {
        const v = probe();
        if (v !== undefined) return resolve(v);
        if (performance.now() >= end) return resolve(null);
        setTimeout(tick, 10);
      };
      tick();
    });
  }

  // Where to click: the element is visible, enabled, in the viewport and not covered.
  function clickable(q) {
    const el = find(q);
    if (!el || el.closest(":disabled")) return undefined;
    let r = el.getBoundingClientRect();
    if (r.bottom <= 0 || r.right <= 0 || r.top >= innerHeight || r.left >= innerWidth) {
      el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
      r = el.getBoundingClientRect();
    }
    const x = r.left + r.width / 2, y = r.top + r.height / 2;
    const top = document.elementFromPoint(x, y);
    if (!top || !(top === el || el.contains(top))) return undefined;
    return { x, y, node: describe(el) };
  }

  function choose(q) {
    const el = field(find(q));
    if (!(el instanceof HTMLSelectElement) || el.closest(":disabled")) return undefined;
    const option = [...el.options].find((o) => norm(o.textContent) === q.value || o.value === q.value);
    if (!option || option.disabled) return undefined;
    option.selected = true;
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    return describe(el);
  }

  function focusForFill(q) {
    const el = field(find(q));
    if (!el || el.closest(":disabled")) return undefined;
    el.scrollIntoView({ block: "nearest", behavior: "instant" });
    el.focus();
    if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
      el.select();
      if (q.value === "") {
        el.value = "";
        el.dispatchEvent(new Event("input", { bubbles: true }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
      }
    } else if (el.isContentEditable) {
      const range = document.createRange();
      range.selectNodeContents(el);
      getSelection().removeAllRanges();
      getSelection().addRange(range);
    } else return undefined;
    return describe(el);
  }

  // An outline in the spirit of Playwright's ariaSnapshot: role "name" per line, nested.
  const ROLE = { A: "link", BUTTON: "button", NAV: "navigation", MAIN: "main", HEADER: "banner",
    FOOTER: "contentinfo", UL: "list", OL: "list", LI: "listitem", SELECT: "combobox", TEXTAREA: "textbox",
    IMG: "img", TABLE: "table", TR: "row", TD: "cell", TH: "columnheader", FORM: "form", SECTION: "region",
    DIALOG: "dialog", P: "paragraph" };
  function role(el) {
    const r = el.getAttribute("role");
    if (r) return r;
    if (/^H[1-6]$/.test(el.tagName)) return "heading";
    if (el.tagName === "INPUT") {
      const t = el.type;
      return t === "checkbox" || t === "radio" ? t : /^(button|submit|reset)$/.test(t) ? "button" : t === "hidden" ? null : "textbox";
    }
    if (el.tagName === "A" && !el.hasAttribute("href")) return null;
    return ROLE[el.tagName] || null;
  }
  function tree() {
    const out = [];
    const walk = (node, depth) => {
      for (const c of node.childNodes) {
        if (out.length > 600) return;
        if (c.nodeType === 3) {
          const t = norm(c.data);
          if (t && node.childElementCount) out.push("  ".repeat(depth) + "- text: " + t.slice(0, 200));
          continue;
        }
        if (c.nodeType !== 1 || /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE)$/.test(c.tagName)) continue;
        if (!c.checkVisibility()) continue;
        const r = role(c);
        if (!r) { walk(c, depth); continue; }
        const name = norm(c.getAttribute("aria-label") || c.getAttribute("alt") || c.getAttribute("placeholder") ||
          (c.childElementCount && r !== "link" && r !== "button" && !/^h/i.test(c.tagName) ? "" : ownText(c)));
        let line = "  ".repeat(depth) + "- " + r + (name ? ' "' + name.slice(0, 200) + '"' : "");
        if (r === "heading") line += " [level=" + c.tagName[1] + "]";
        if (c.value && r === "textbox") line += ": " + c.value;
        out.push(line);
        if (c.childElementCount) walk(c, depth + 1);
      }
    };
    if (document.body) walk(document.body, 0);
    return out.join("\n").slice(0, 18000);
  }

  // The state of the page: URL, title, accessibility outline and up to 80 elements.
  function observe() {
    return {
      url: location.href,
      title: document.title,
      tree: tree(),
      elements: [...document.querySelectorAll("input,textarea,button,a,select,[role],[data-testid]")]
        .slice(0, 80)
        .map((el) => ({
          text: el.textContent?.trim().slice(0, 100),
          selector: el.id ? "#" + CSS.escape(el.id) : undefined,
          placeholder: el.getAttribute("placeholder"),
          label: el.getAttribute("aria-label"),
        })),
    };
  }

  window.__tapify = {
    find: (q, timeout) => until(() => { const el = find(q, true); return el ? { ...describe(el), ...held(field(el)) } : undefined; }, timeout),
    gone: (q, timeout) => until(() => (find(q, true) ? undefined : true), timeout),
    clickable: (q, timeout) => until(() => clickable(q), timeout),
    choose: (q, timeout) => until(() => choose(q), timeout),
    focusForFill: (q, timeout) => until(() => focusForFill(q), timeout),
    observe,
  };
})();
