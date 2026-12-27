// Checks that a tab whose session ended elsewhere says so and reloads to
// sign in, in jsdom, against a running web preview that asks for a key.
// Not run by `cargo test`: it needs Node and jsdom.
//
//   cargo run -p kkt-webapp-preview -- --bind 127.0.0.1:7499 --seed 7 --access-key-file <file>
//   cd crates/kkt-web/web_script && npm ci && node signed_out.mjs http://127.0.0.1:7499 <file>
//
// The live feed is a stand-in: the check drops it by hand, as the server
// does when the session ends, and the page's own script does the rest.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { JSDOM, VirtualConsole } from "jsdom";

const [base, keyFile] = process.argv.slice(2);
if (!base || !keyFile) throw new Error("usage: node signed_out.mjs <preview base URL> <key file>");
const key = readFileSync(keyFile, "utf8").trim();

// Sign in, as the login form does.
const login = await fetch(`${base}/login`, {
  method: "POST",
  redirect: "manual",
  headers: { "Content-Type": "application/x-www-form-urlencoded", Origin: base },
  body: new URLSearchParams({ key }),
});
const cookie = (login.headers.get("set-cookie") ?? "").split(";")[0];
assert.match(cookie, /^kkt_session=/, "signing in sets the session cookie");
const withCookie = (opts = {}) => ({ ...opts, headers: { ...(opts.headers ?? {}), Cookie: cookie } });

const html = await (await fetch(`${base}/`, withCookie())).text();
let source = null;
let reloads = 0;
const virtualConsole = new VirtualConsole();
virtualConsole.on("jsdomError", (e) => {
  // jsdom cannot navigate, and says so when the page reloads.
  if (/navigation/.test(e.message)) reloads += 1;
  else throw e;
});
const dom = new JSDOM(html, {
  url: `${base}/`,
  runScripts: "dangerously",
  virtualConsole,
  beforeParse(window) {
    window.TextEncoder = TextEncoder;
    window.fetch = (url, opts) => fetch(new URL(url, base), withCookie(opts));
    window.EventSource = class {
      static CONNECTING = 0;
      static OPEN = 1;
      static CLOSED = 2;
      constructor() { this.readyState = 1; this.closed = false; source = this; }
      addEventListener() {}
      close() { this.readyState = 2; this.closed = true; }
    };
    window.scrollTo = () => {};
    window.scrollBy = () => {};
  },
});
const { document } = dom.window;
const status = () => document.getElementById("live").textContent;
const settle = (ms) => new Promise((r) => setTimeout(r, ms));
const drop = () => { source.readyState = 0; source.onerror(); };

// While the session is live, a dropped feed is left to reconnect.
drop();
await settle(300);
assert.equal(status(), "reconnecting…");
assert.equal(source.closed, false);
assert.equal(reloads, 0);
console.log("ok: a live session's dropped feed reconnects");

// Another tab signs out; the next drop finds the session ended.
const token = document.querySelector('form.signout input[name="form_token"]').value;
const logout = await fetch(`${base}/logout`, withCookie({
  method: "POST",
  redirect: "manual",
  headers: { "Content-Type": "application/x-www-form-urlencoded", Origin: base },
  body: new URLSearchParams({ form_token: token }),
}));
assert.ok(logout.status >= 300 && logout.status < 400, `signing out redirects: ${logout.status}`);
drop();
for (let i = 0; i < 100 && reloads === 0; i++) await settle(10);
assert.equal(status(), "signed out");
assert.equal(source.closed, true);
assert.equal(reloads, 1);
console.log("ok: a signed-out tab says so and reloads");
dom.window.close();
