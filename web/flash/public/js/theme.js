// Before the first paint: the saved theme, else the system's; and whether this browser can
// install at all (a touch screen without Web Serial gets the phone layout, whatever its width).
(function () {
  var saved = null;
  try { saved = localStorage.getItem('theme'); } catch (e) { /* private mode */ }
  var dark = saved ? saved === 'dark' : matchMedia('(prefers-color-scheme: dark)').matches;
  var root = document.documentElement;
  root.setAttribute('data-theme', dark ? 'dark' : 'light');
  var serial = 'serial' in navigator;
  if (serial) root.classList.add('has-serial');
  else if (matchMedia('(pointer: coarse)').matches) root.classList.add('touch-only');
})();
