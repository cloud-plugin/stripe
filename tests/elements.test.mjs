import { test } from "node:test";
import assert from "node:assert/strict";
import { mountCheckout } from "../examples/elements.mjs";
test("reject live or non-Elements sessions before initializing Stripe", async () => {
  await assert.rejects(mountCheckout({ publishableKey: "pk_live_invalid" }));
  await assert.rejects(mountCheckout({ publishableKey: "pk_test_fixture", session: {url:"https://example.test"} }));
});
for (const [locale, expected] of [[undefined, "Subscribe for 9,00 € per month"], ["de-AT", "Für 9,00 € pro Monat abonnieren"], ["fr", "Subscribe for 9,00 € per month"]])
test("mount fields, confirm once, handle a decline and unmount " + locale, async () => {
  let change, submit, resolve, attempts = 0, mounted = 0;
  const button = {}, message = {}, total = {};
  const form = {
    querySelector: s => s.includes("button") ? button : s.includes("alert") ? message : total,
    addEventListener: (_, fn) => submit = fn, removeEventListener: () => submit = null,
  };
  const field = () => ({mount() {mounted++}, unmount() {mounted--}});
  globalThis.window = {Stripe: () => ({initCheckoutElementsSdk: () => ({
    on: (_, fn) => change = fn,
    createContactDetailsElement: field, createBillingAddressElement: field, createPaymentElement: field,
    loadActions: async () => ({ actions: { confirm() {attempts++; return new Promise(r => resolve = r)} } }),
  })})};
  const destroy = await mountCheckout({form, locale, publishableKey:"pk_test_fixture",
    session:{id:"cs_test_fixture",ui_mode:"elements",client_secret:"fixture"}});
  assert.equal(mounted,3);
  assert.equal(button.disabled,true);
  change({canConfirm:true,total:{total:{amount:"9,00 €"}}});
  assert.equal(button.textContent,expected);
  const event = { preventDefault() {} };
  const pending = submit(event);
  await submit(event);
  assert.equal(attempts,1);
  resolve({type:"error",error:{message:"Declined"}});
  await pending;
  assert.equal(message.textContent,"Declined");
  assert.equal(button.disabled,false);
  destroy();
  assert.equal(mounted,0);
  assert.equal(submit,null);
  delete globalThis.window;
});
