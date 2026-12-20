// Run from operator_billing.py. The operator and plugin are real, Core identity is a fixture.
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { writeFileSync } from "node:fs";
const [cloud, plugin, dir] = process.argv.slice(2);
const { createOperator } = await import(cloud + "/apps/operator/server.ts");
const { loadConfig, sealCookie, now } = await import(cloud + "/apps/console/auth.ts");
const origin = "https://operator.example.org";
const coreOrigin = "http://127.0.0.1:8090";
const path = "/plugins/stripe/connect";
writeFileSync(dir + "/key", randomBytes(32).toString("hex"), {mode:0o600});
writeFileSync(dir + "/operator.json", JSON.stringify({
  origin, coreOrigin, issuer: origin, clientId:"staff", scopes:"openid", sessionKeyFile:"key",
  stripePlugin: {origin:plugin, tokenFile:"operator"}
}));
const config = loadConfig(dir + "/operator.json");
const app = createOperator(config, async (url:string, init:RequestInit) => {
  if (url === coreOrigin + "/v1/operator/saas") return Response.json({namedStaff:true});
  assert.equal(new URL(url).origin, plugin);
  return fetch(url,init);
});
const cookie = sealCookie(config, "__Host-spitzli-operator-session", {csrf:"fixture",accessToken:"staff"}, now()+60,"/").split(";")[0];
const post = (body:string) => app(new Request(origin+path, {method:"POST", headers:{cookie,origin},body:new URLSearchParams("csrf=fixture&"+body)}));
const page = await app(new Request(origin+path,{headers:{cookie}}));
assert.equal(page.status,200);
const first = await page.text();
assert.match(first,/acct_fixture/);
assert.match(first,/<html lang="en"/);
const start = await post("action=connect");
assert.equal(start.status,200);
const browser = start.headers.get("set-cookie").split(";")[0];
const state = (await start.text()).match(/state=([a-f0-9]{64})/)?.[1];
assert.ok(state);
const result = await app(new Request(origin+path+"/oauth/callback?error=access_denied&state="+state,
  {headers:{cookie:cookie+"; "+browser}}));
assert.equal(result.headers.get("location"),path+"?notice=failed");
// Render the real operator with Chromium and persist the toggles through Rust/PostgreSQL.
const { chromium } = await import(cloud + "/node_modules/playwright/index.mjs");
const chromiumBrowser = await chromium.launch();
try {
  const view = await chromiumBrowser.newPage();
  view.setDefaultTimeout(5000);
  let language = "fr";
  await view.route("**/*", async route => {
    const req = route.request();
    if (new URL(req.url()).origin !== origin) return route.abort();
    const response = await app(new Request(req.url(), {
      method: req.method(), body: req.postData(),
      headers: { ...req.headers(), cookie, "accept-language": language },
    }));
    if (req.method() === "POST") {
      assert.equal(response.status, 303);
      assert.equal(response.headers.get("location"), path + "?notice=saved");
      return route.fulfill({ status: 204 });
    }
    return route.fulfill({ status: response.status, headers: Object.fromEntries(response.headers),
      body: Buffer.from(await response.arrayBuffer()) });
  });
  await view.goto(origin + path);
  await view.getByLabel("Enable Checkout").check();
  await view.getByLabel("Enable customer portal").uncheck();
  const write = view.waitForResponse(r => r.request().method() === "POST");
  await view.getByRole("button", {name: "Save settings"}).click();
  assert.equal((await write).status(), 204);
  await view.goto(origin + path + "?notice=saved");
  await view.getByText("Stripe settings saved.").waitFor();
  language = "de-AT";
  await view.reload();
  await view.getByText("Stripe-Einstellungen gespeichert.").waitFor();
  assert.equal(await view.getByLabel("Checkout aktivieren").isChecked(), true);
  assert.equal(await view.getByLabel("Kundenportal aktivieren").isChecked(), false);
} finally {
  await chromiumBrowser.close();
}
console.log("Chromium, Cloud operator, Stripe provider and database integration passed.");
