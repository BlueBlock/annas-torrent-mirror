(function () {
  const THEME_KEY = "atm_theme";
  const MODE_KEY = "atm_mode";

  function currentTheme() {
    return document.documentElement.dataset.theme === "archive"
      ? "archive"
      : "console";
  }

  function currentMode() {
    return document.documentElement.dataset.mode === "light" ? "light" : "dark";
  }

  function applyState(theme, mode, persist) {
    document.documentElement.dataset.theme = theme;
    document.documentElement.dataset.mode = mode;

    if (persist) {
      try {
        localStorage.setItem(THEME_KEY, theme);
        localStorage.setItem(MODE_KEY, mode);
      } catch (_) {}
    }

    document.querySelectorAll("[data-set-theme]").forEach((btn) => {
      const active = btn.getAttribute("data-set-theme") === theme;
      btn.setAttribute("aria-pressed", active ? "true" : "false");
    });

    const modeBtn = document.getElementById("modeToggle");
    if (modeBtn) {
      const next = mode === "dark" ? "light" : "dark";
      modeBtn.setAttribute("aria-label", `Switch to ${next} mode`);
      modeBtn.setAttribute("title", `Switch to ${next} mode`);
    }

    window.dispatchEvent(
      new CustomEvent("atm:themechange", { detail: { theme, mode } })
    );
  }

  function initThemeControls() {
    applyState(currentTheme(), currentMode(), false);

    document.querySelectorAll("[data-set-theme]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const nextTheme = btn.getAttribute("data-set-theme") || "console";
        applyState(nextTheme, currentMode(), true);
      });
    });

    const modeBtn = document.getElementById("modeToggle");
    if (modeBtn) {
      modeBtn.addEventListener("click", () => {
        const nextMode = currentMode() === "dark" ? "light" : "dark";
        applyState(currentTheme(), nextMode, true);
      });
    }
  }

  function initCopyButtons() {
    document.addEventListener("click", async (e) => {
      const btn = e.target.closest("[data-copy]");
      if (!btn) return;
      const text = btn.getAttribute("data-copy");
      if (!text) return;

      let ok = false;
      try {
        if (navigator.clipboard && navigator.clipboard.writeText) {
          await navigator.clipboard.writeText(text);
          ok = true;
        }
      } catch (_) {}

      if (!ok) {
        const ta = document.createElement("textarea");
        ta.value = text;
        ta.style.position = "fixed";
        ta.style.opacity = "0";
        document.body.appendChild(ta);
        ta.select();
        try {
          ok = document.execCommand("copy");
        } catch (_) {}
        ta.remove();
      }

      if (ok) {
        const label = btn.querySelector("[data-copy-label]") || btn;
        const original = label.textContent;
        btn.classList.add("is-copied");
        label.textContent = "Copied";
        window.setTimeout(() => {
          btn.classList.remove("is-copied");
          label.textContent = original;
        }, 1400);
      }
    });
  }

  function initBudgetPresets() {
    const input = document.getElementById("maxTB");
    const chips = document.querySelectorAll("[data-budget-preset]");
    if (!input || chips.length === 0) return;

    function syncChips() {
      const val = input.value.trim();
      chips.forEach((chip) => {
        const target = chip.getAttribute("data-budget-preset") || "";
        chip.classList.toggle("is-active", val === target);
      });
    }

    chips.forEach((chip) => {
      chip.addEventListener("click", () => {
        input.value = chip.getAttribute("data-budget-preset") || "";
        syncChips();
        input.focus();
      });
    });

    input.addEventListener("input", syncChips);
    syncChips();
  }

  function initSearchShortcut() {
    const searchInput = document.querySelector(
      'input[type="search"][data-shortcut-slash]'
    );
    if (!searchInput) return;

    document.addEventListener("keydown", (e) => {
      if (e.key !== "/" || e.ctrlKey || e.metaKey || e.altKey) return;
      const tag = (document.activeElement && document.activeElement.tagName) || "";
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
      e.preventDefault();
      searchInput.focus();
      searchInput.select();
    });
  }

  function initClientFilter() {
    const input = document.getElementById("groupQuickFilter");
    const tbody = document.getElementById("groupTableBody");
    const counter = document.getElementById("groupVisibleCount");
    if (!input || !tbody) return;

    const rows = Array.from(tbody.querySelectorAll("tr"));
    input.addEventListener("input", () => {
      const q = input.value.trim().toLowerCase();
      let visible = 0;
      for (const row of rows) {
        const hay = (row.getAttribute("data-filter-text") || "").toLowerCase();
        const match = !q || hay.includes(q);
        row.style.display = match ? "" : "none";
        if (match) visible += 1;
      }
      if (counter) {
        counter.textContent = String(visible);
      }
    });
  }

  window.ATMTheme = {
    cssVar(name) {
      return getComputedStyle(document.documentElement)
        .getPropertyValue(name)
        .trim();
    },
  };

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => {
      initThemeControls();
      initCopyButtons();
      initBudgetPresets();
      initSearchShortcut();
      initClientFilter();
    });
  } else {
    initThemeControls();
    initCopyButtons();
    initBudgetPresets();
    initSearchShortcut();
    initClientFilter();
  }
})();
