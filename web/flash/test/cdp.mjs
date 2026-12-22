// A minimal headless Chrome driver over the DevTools protocol pipe (no dependencies).
//
// Chrome: $CHROME, else google-chrome, google-chrome-stable, chromium or chromium-browser in PATH.
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

export function findChrome() {
  if (process.env.CHROME) return process.env.CHROME;
  for (const name of ['google-chrome', 'google-chrome-stable', 'chromium', 'chromium-browser']) {
    try {
      return execFileSync('sh', ['-c', `command -v ${name}`], { encoding: 'utf8' }).trim();
    } catch { /* next */ }
  }
  return null;
}

export async function launch() {
  const bin = findChrome();
  if (!bin) throw new Error('no Chrome: set CHROME to a Chrome or Chromium binary');
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'flash-test-chrome-'));
  const proc = spawn(bin, [
    '--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run', '--no-default-browser-check',
    '--disable-extensions', '--hide-scrollbars', '--remote-debugging-pipe', `--user-data-dir=${profile}`,
    'about:blank',
  ], { stdio: ['ignore', 'ignore', 'pipe', 'pipe', 'pipe'] });
  let stderr = '';
  proc.stderr.on('data', (d) => { stderr += d; });
  const toChrome = proc.stdio[3];
  const fromChrome = proc.stdio[4];
  let nextId = 1;
  const waiting = new Map();
  const listeners = [];
  let buf = '';
  fromChrome.on('data', (chunk) => {
    buf += chunk.toString('utf8');
    let at;
    while ((at = buf.indexOf('\0')) >= 0) {
      const msg = JSON.parse(buf.slice(0, at));
      buf = buf.slice(at + 1);
      if (msg.id && waiting.has(msg.id)) {
        const { resolve, reject } = waiting.get(msg.id);
        waiting.delete(msg.id);
        if (msg.error) reject(new Error(`${msg.error.message} ${msg.error.data || ''}`));
        else resolve(msg.result);
      } else if (msg.method) {
        for (const l of listeners) l(msg);
      }
    }
  });
  const exited = new Promise((r) => proc.on('exit', r));
  const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
    const id = nextId++;
    waiting.set(id, { resolve, reject });
    toChrome.write(JSON.stringify({ id, method, params, sessionId }) + '\0');
  });
  await Promise.race([send('Browser.getVersion'), exited.then(() => { throw new Error('Chrome exited: ' + stderr.slice(-2000)); })]);

  return {
    /** `touch`: a phone or tablet (touch screen, mobile viewport); `scale`: device pixel ratio. */
    async newPage({ width = 1440, height = 900, dark = false, touch = false, scale = 1 } = {}) {
      const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
      const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
      const s = (method, params) => send(method, params, sessionId);
      const errors = [];
      const consoleLines = [];
      listeners.push((msg) => {
        if (msg.sessionId !== sessionId) return;
        if (msg.method === 'Runtime.exceptionThrown') errors.push(msg.params.exceptionDetails.exception?.description || msg.params.exceptionDetails.text);
        if (msg.method === 'Runtime.consoleAPICalled') consoleLines.push(msg.params.args.map((a) => a.value ?? a.description).join(' '));
        if (msg.method === 'Log.entryAdded' && msg.params.entry.level === 'error') errors.push(msg.params.entry.text);
      });
      await s('Page.enable');
      await s('Runtime.enable');
      await s('Log.enable');
      await s('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: scale, mobile: touch });
      if (touch) await s('Emulation.setTouchEmulationEnabled', { enabled: true, maxTouchPoints: 5 });
      await s('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: dark ? 'dark' : 'light' }, { name: 'prefers-reduced-motion', value: 'reduce' }] });
      const page = {
        errors, consoleLines,
        send: s,
        async addInitScript(source) { await s('Page.addScriptToEvaluateOnNewDocument', { source }); },
        async goto(url) {
          await s('Page.navigate', { url });
          await page.waitFor('document.readyState === "complete"');
        },
        async eval(expression) {
          const r = await s('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
          if (r.exceptionDetails) throw new Error('page: ' + (r.exceptionDetails.exception?.description || r.exceptionDetails.text));
          return r.result.value;
        },
        async waitFor(expression, timeout = 20000) {
          const end = Date.now() + timeout;
          for (;;) {
            let v;
            try { v = await page.eval(expression); } catch { v = false; }
            if (v) return v;
            if (Date.now() > end) throw new Error('timed out waiting for: ' + expression);
            await new Promise((r) => setTimeout(r, 50));
          }
        },
        async click(selector) {
          await page.eval(`(() => { const e = document.querySelector(${JSON.stringify(selector)}); if (!e) throw new Error('no ${selector}'); e.click(); return true; })()`);
        },
        /** Types into the focused field, over what is selected there. */
        async type(text) { await s('Input.insertText', { text }); },
        async key(key) {
          const windowsVirtualKeyCode = { Enter: 13, Escape: 27, ArrowUp: 38, ArrowDown: 40 }[key];
          await s('Input.dispatchKeyEvent', { type: 'keyDown', key, code: key, windowsVirtualKeyCode, text: key === 'Enter' ? '\r' : undefined });
          await s('Input.dispatchKeyEvent', { type: 'keyUp', key, code: key, windowsVirtualKeyCode });
        },
        /** `full`: the whole page, not just the window. */
        async screenshot(file, { full = false } = {}) {
          await new Promise((r) => setTimeout(r, 150));
          let clip;
          if (full) {
            const { cssContentSize: c } = await s('Page.getLayoutMetrics');
            clip = { x: 0, y: 0, width, height: Math.max(height, Math.ceil(c.height)), scale: 1 };
          }
          const r = await s('Page.captureScreenshot', { format: 'png', ...(clip ? { clip, captureBeyondViewport: true } : {}) });
          fs.writeFileSync(file, Buffer.from(r.data, 'base64'));
        },
        async close() { await send('Target.closeTarget', { targetId }); },
      };
      return page;
    },
    async close() {
      try { await send('Browser.close'); } catch { /* gone */ }
      const t = setTimeout(() => proc.kill('SIGKILL'), 3000);
      await exited;
      clearTimeout(t);
      fs.rmSync(profile, { recursive: true, force: true });
    },
  };
}
