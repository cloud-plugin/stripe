import { de } from "./locale/de.mjs";

/**
 * Mount Stripe's sandbox fields into an application's existing form.
 * Load https://js.stripe.com/endive/stripe.js from Stripe first.
 * Supply the authorized customer's session from the application's backend.
 * Never call the operator endpoints from a customer browser.
 */
export async function mountCheckout({ form, session, publishableKey, stripeAccount, appearance, locale = "en" }) {
  const language = /^de(?:-|$)/i.test(locale) ? "de" : "en";
  const gettext = msgid => language === "de" ? de[msgid] ?? msgid : msgid;
  if (!publishableKey?.startsWith("pk_test_") || session?.ui_mode !== "elements" ||
      !session.id?.startsWith("cs_test_") || !session.client_secret) {
    throw new Error(gettext("Expected an Elements sandbox session"));
  }
  form.lang = language;
  form.querySelector("[data-contact-title]").textContent = gettext("Contact");
  form.querySelector("[data-address-title]").textContent = gettext("Billing address");
  form.querySelector("[data-payment-title]").textContent = gettext("Payment method");
  const button = form.querySelector("button[type=submit]");
  const message = form.querySelector("[role=alert]");
  button.disabled = true;
  const stripe = window.Stripe(publishableKey, { locale: language, ...(stripeAccount ? { stripeAccount } : {}) });
  const checkout = stripe.initCheckoutElementsSdk({
    clientSecret: Promise.resolve(session.client_secret),
    elementsOptions: { appearance: appearance ?? {} },
  });
  let ready = false;
  let busy = false;
  let actions;
  function refresh() {
    button.disabled = !ready || !actions || busy;
  }
  checkout.on("change", (updated) => {
    ready = updated.canConfirm;
    button.textContent = gettext("Subscribe for {amount} per month")
      .replace("{amount}", () => updated.total.total.amount);
    refresh();
  });
  const fields = [
    [checkout.createContactDetailsElement(), "[data-contact]"],
    [checkout.createBillingAddressElement(), "[data-address]"],
    [checkout.createPaymentElement(), "[data-payment]"],
  ];
  for (const [field, selector] of fields) field.mount(form.querySelector(selector));
  async function submit(event) {
    event.preventDefault();
    if (!ready || !actions || busy) return;
    busy = true;
    refresh();
    message.textContent = "";
    try {
      const result = await actions.confirm();
      if (result?.type === "error" || result?.error) {
        message.textContent = result.error?.message || gettext("Please review your payment details.");
        busy = false;
      }
    } catch {
      // Preserve the session and check its outcome before a new attempt.
      message.textContent = gettext("Check the payment status before trying again.");
    }
    refresh();
  }
  form.addEventListener("submit", submit);
  const destroy = () => {
    form.removeEventListener("submit", submit);
    for (const [field] of fields) field.unmount();
    button.disabled = true;
  };
  try {
    const loaded = await checkout.loadActions();
    if (!loaded.actions) throw new Error(gettext("Stripe Checkout unavailable"));
    actions = loaded.actions;
    refresh();
    return destroy;
  } catch (error) {
    destroy();
    throw error;
  }
}
