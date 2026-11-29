// Theme registry and early theme bootstrap.
//
// Loaded synchronously from <head> so the saved theme is applied before the
// first paint (no flash of the default theme). Each theme is a set of CSS
// custom properties (plus optional structural overrides) in index.html,
// selected by the `data-theme` attribute on <html>. `data-scheme` tells
// scheme-dependent code (date pickers, native controls) whether the theme is
// light or dark.
(function () {
  "use strict";

  const STORAGE_KEY = "flexorama-theme";
  const LEGACY_STORAGE_KEY = "theme-preference";
  const DEFAULT_THEME = "dark";

  const THEMES = [
    { id: "dark", name: "Classic Dark", scheme: "dark" },
    { id: "light", name: "Classic Light", scheme: "light" },
    { id: "mission-control", name: "Mission Control", scheme: "dark" },
    { id: "editorial", name: "Editorial", scheme: "light" },
  ];

  function find(id) {
    return THEMES.find((theme) => theme.id === id) || null;
  }

  function readStored() {
    try {
      return localStorage.getItem(STORAGE_KEY) || localStorage.getItem(LEGACY_STORAGE_KEY);
    } catch (_) {
      return null;
    }
  }

  function apply(id) {
    const theme = find(id) || find(DEFAULT_THEME);
    const root = document.documentElement;
    root.dataset.theme = theme.id;
    root.dataset.scheme = theme.scheme;
    root.style.colorScheme = theme.scheme;
    return theme;
  }

  function save(id) {
    try {
      localStorage.setItem(STORAGE_KEY, id);
    } catch (_) {
      // Storage can be unavailable (private mode, blocked site data).
    }
  }

  function initial() {
    const stored = readStored();
    return find(stored) ? stored : DEFAULT_THEME;
  }

  // Read a CSS custom property of the active theme.
  function token(name, fallback) {
    const value = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
    return value || fallback;
  }

  window.FlexoramaThemes = { list: THEMES, find, apply, save, initial, token };
  apply(initial());
})();
