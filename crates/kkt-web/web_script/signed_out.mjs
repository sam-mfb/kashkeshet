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
const settle = (ms) => new Promise((r) => setTimeout(r, ms));
const form = { "Content-Type": "application/x-www-form-urlencoded", Origin: base };

/// A newly signed-in tab on the front page, with its script running.
/// `hold()` makes the page's next request wait, once answered, until
/// `release()`; `drop(state)` drops the feed, leaving it reconnecting
/// (`0`) or refused (`2`); `signOut()` signs out as another tab would.
async function tab() {
  const login = await fetch(`${base}/login`, {
    method: "POST", redirect: "manual", headers: form, body: new URLSearchParams({ key }),
  });
  const cookie = (login.headers.get("set-cookie") ?? "").split(";")[0];
  assert.match(cookie, /^kkt_session=/, "signing in sets the session cookie");
  const withCookie = (opts = {}) => ({ ...opts, headers: { ...(opts.headers ?? {}), Cookie: cookie } });
  const html = await (await fetch(`${base}/`, withCookie())).text();
  let source = null;
  let gate = null;
  const state = { reloads: 0, requests: 0 };
  const virtualConsole = new VirtualConsole();
  virtualConsole.on("jsdomError", (e) => {
    // jsdom cannot navigate, and says so when the page reloads.
    if (/navigation/.test(e.message)) state.reloads += 1;
    else throw e;
  });
  const dom = new JSDOM(html, {
    url: `${base}/`,
    runScripts: "dangerously",
    virtualConsole,
    beforeParse(window) {
      window.TextEncoder = TextEncoder;
      window.fetch = async (url, opts) => {
        state.requests += 1;
        const res = await fetch(new URL(url, base), withCookie(opts));
        if (gate) await gate.promise;
        return res;
      };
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
  return {
    state,
    source: () => source,
    status: () => document.getElementById("live").textContent,
    drop(readyState) { source.readyState = readyState; source.onerror(); },
    hold() { let release; gate = { promise: new Promise((r) => { release = r; }) }; gate.release = release; },
    release() { const g = gate; gate = null; g.release(); },
    async signOut() {
      const token = document.querySelector('form.signout input[name="form_token"]').value;
      const res = await fetch(`${base}/logout`, withCookie({
        method: "POST", redirect: "manual", headers: form, body: new URLSearchParams({ form_token: token }),
      }));
      assert.ok(res.status >= 300 && res.status < 400, `signing out redirects: ${res.status}`);
    },
    async reloaded() { for (let i = 0; i < 100 && state.reloads === 0; i++) await settle(10); },
    close: () => dom.window.close(),
  };
}

// While the session is live, a dropped feed is left to reconnect; once
// another tab signs out, the next drop finds the session ended.
{
  const t = await tab();
  t.drop(0);
  await settle(300);
  assert.equal(t.status(), "reconnecting…");
  assert.equal(t.source().closed, false);
  assert.equal(t.state.reloads, 0);
  console.log("ok: a live session's dropped feed reconnects");
  await t.signOut();
  t.drop(0);
  await t.reloaded();
  assert.equal(t.status(), "signed out");
  assert.equal(t.source().closed, true);
  assert.equal(t.state.reloads, 1);
  console.log("ok: a signed-out tab says so and reloads");
  t.close();
}

// A check answered before the sign-out, but late, does not hide a drop
// that came while it ran: the page asks again.
{
  const t = await tab();
  t.hold();
  t.drop(0);
  for (let i = 0; i < 100 && t.state.requests === 0; i++) await settle(10);
  await settle(200);
  await t.signOut();
  t.drop(2);
  assert.equal(t.status(), "disconnected: reload the page");
  t.release();
  await t.reloaded();
  assert.equal(t.state.requests, 2, "a second check after the first is answered");
  assert.equal(t.status(), "signed out");
  assert.equal(t.state.reloads, 1);
  console.log("ok: a drop during a check that answers late is checked again");
  t.close();
}
