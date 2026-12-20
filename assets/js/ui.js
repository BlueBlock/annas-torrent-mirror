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

  function initCatalogFilters() {
    const quickInput = document.getElementById("groupQuickFilter");
    const counter = document.getElementById("groupVisibleCount");
    const tierButtons = Array.from(document.querySelectorAll("[data-tier-filter]"));
    const emptyTierEl = document.getElementById("tierFilterEmpty");
    const tables = Array.from(document.querySelectorAll("table.data-table[data-filterable]"));
    if (tables.length === 0) return;

    let activeTier = "all";

    function matchesTier(row, tier) {
      const seeders = Number(row.getAttribute("data-sort-seeders") || "0");
      if (tier === "low") return seeders < 4;
      if (tier === "zero") return seeders === 0;
      if (tier === "stuck") return row.getAttribute("data-is-stuck") === "1";
      if (tier === "dropping") return row.getAttribute("data-is-dropping") === "1";
      if (tier === "healthy") return seeders >= 4;
      return true;
    }

    function applyFilters() {
      const q = quickInput ? quickInput.value.trim().toLowerCase() : "";
      let totalVisible = 0;

      for (const table of tables) {
        const tbody = table.tBodies[0];
        if (!tbody) continue;
        let tableVisible = 0;

        for (const row of Array.from(tbody.rows)) {
          const hay = (row.getAttribute("data-filter-text") || "").toLowerCase();
          const matchText = !q || hay.includes(q);
          const matchTier = matchesTier(row, activeTier);
          const visible = matchText && matchTier;
          row.style.display = visible ? "" : "none";
          if (visible) {
            tableVisible += 1;
            totalVisible += 1;
          }
        }

        const section = table.closest(".group-section");
        if (section) {
          section.style.display = tableVisible > 0 ? "" : "none";
        }
      }

      if (counter) {
        counter.textContent = String(totalVisible);
      }
      if (emptyTierEl) {
        emptyTierEl.style.display = totalVisible === 0 ? "block" : "none";
      }
    }

    tierButtons.forEach((btn) => {
      btn.addEventListener("click", () => {
        activeTier = btn.getAttribute("data-tier-filter") || "all";
        tierButtons.forEach((b) =>
          b.setAttribute("aria-pressed", b === btn ? "true" : "false")
        );
        applyFilters();
      });
    });

    if (quickInput) {
      quickInput.addEventListener("input", applyFilters);
    }
  }

  function initTableSorting() {
    document.querySelectorAll("table.data-table").forEach((table) => {
      const buttons = Array.from(table.querySelectorAll("thead .sort-btn[data-sort-key]"));
      const tbody = table.tBodies[0];
      if (!tbody || buttons.length === 0) return;

      buttons.forEach((btn) => {
        btn.addEventListener("click", () => {
          const key = btn.getAttribute("data-sort-key");
          const numeric = btn.getAttribute("data-sort-type") === "num";
          const current = btn.getAttribute("data-sort-dir");
          const nextDir = current === "asc" ? "desc" : "asc";

          buttons.forEach((b) => b.removeAttribute("data-sort-dir"));
          btn.setAttribute("data-sort-dir", nextDir);

          const rows = Array.from(tbody.rows);
          const mult = nextDir === "asc" ? 1 : -1;

          rows.sort((a, b) => {
            const av = a.getAttribute(`data-sort-${key}`) || "";
            const bv = b.getAttribute(`data-sort-${key}`) || "";
            if (numeric) {
              const diff = Number(av) - Number(bv);
              if (diff !== 0) return diff * mult;
              if (key === "seeders") {
                const la = Number(a.getAttribute("data-sort-leechers") || "0");
                const lb = Number(b.getAttribute("data-sort-leechers") || "0");
                return (la - lb) * mult;
              }
              return 0;
            }
            return av.localeCompare(bv, undefined, { numeric: true, sensitivity: "base" }) * mult;
          });

          const frag = document.createDocumentFragment();
          for (const row of rows) frag.appendChild(row);
          tbody.appendChild(frag);
        });
      });
    });
  }

  window.ATMTheme = {
    cssVar(name) {
      return getComputedStyle(document.documentElement)
        .getPropertyValue(name)
        .trim();
    },
  };

  function boot() {
    initThemeControls();
    initCopyButtons();
    initBudgetPresets();
    initSearchShortcut();
    initCatalogFilters();
    initTableSorting();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", boot);
  } else {
    boot();
  }
})();
