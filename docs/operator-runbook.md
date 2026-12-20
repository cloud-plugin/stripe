# Stripe-Test und Betriebsübergabe

Das optionale Payment-Plugin arbeitet im Stripe-Testmodus.
Die [Einrichtung](../README.md) beschreibt die Betreiberansicht, OAuth,
direkte Schlüssel, Checkout und Kundenportal. Die folgenden Schritte
beschreiben den separat nutzbaren Webhook-Eingang.
Die Webhook-URL und PostgreSQL laufen lokal. Der Adapter prüft den unveränderten
Request-Body und antwortet für ausgewählte Ereignisse erst nach dem Commit.
Er speichert Umgebung, Konto, Event-ID, Typ, Ressourcen-ID und Empfangszeit.
Signierte Ereignisse außerhalb der Auswahlliste werden bestätigt und verworfen.
Für ein direktes Konto bestimmt das dedizierte Signing Secret die
Kontobindung. Stripe kann zusätzlich `account` oder `context` senden. Jeder
vorhandene Wert muss dann exakt zur konfigurierten Account-ID passen. Ein
dediziertes Secret je Endpunkt, Konto und Umgebung ist dafür Voraussetzung.
Die Prüfung von `livemode=false` akzeptiert auch den Stripe-Testmodus eines
Live-Kontos.

## Testkatalog und Zahlungsfluss

Die erste Sandbox-Abnahme verwendet automatisiertes App-Hosting für 9,00 EUR
pro Monat und die Stripe-Kategorie `txcd_10701100` für Website Hosting.
Material für andere Angebote und steuerliche Freigaben leitet sich aus dem
tatsächlichen Produkt ab. Die Sandbox-Testzahlung lief in Deutschland als
B2C-Szenario mit Stripe Managed Payments. Die aus dem Checkout entstandene
Testrechnung wurde von Link ausgestellt. Der Zahlungsclient verwendet die API-Version 2026-11-18.endive und prüft
Preis, Produkt, Währung, Intervall und Steuerkategorie vor dem Checkout.
Die Verfügbarkeit dieser Version im Zielkonto ist vor Freigabe zu prüfen.
[Stripe-Setup](https://docs.stripe.com/payments/managed-payments/set-up) ·
[Stripe-Steuerkategorien](https://docs.stripe.com/tax/tax-codes)

## Echte Stripe-Zustellung an den lokalen Testdienst

1. Eine frische lokale Plugin-Datenbank verwenden und
   [die Migration](../sql/0001_webhook_inbox.sql) einmal als Schema-Owner
   anwenden. Der Anwendungsrolle `CONNECT` auf die Datenbank, `USAGE` auf
   `stripe_inbox` sowie `SELECT, INSERT` auf
   `stripe_inbox.incoming_events` geben. Der Testadapter erwartet eine
   Loopback-Adresse oder einen lokalen Unix-Socket.
2. In [der Stripe CLI](https://docs.stripe.com/cli) mit der Sandbox anmelden.
   Snapshot-Weiterleitung starten. Das zu diesem Listener gehörende Signing
   Secret direkt in die lokal gemountete Secret-Datei schreiben. Der Adapter
   liest sie beim Start. Änderungen an der Datei erfordern einen Neustart.
3. [config.example.yml](../config.example.yml) mit Sandbox-Konto und
   Secret-Dateipfad kopieren. `SPITZLI_STRIPE_INBOX_DSN` aus dem lokalen
   Secret-Mount bereitstellen. `cargo run --locked -- CONFIG.yml` starten.
   `GET http://127.0.0.1:8790/readyz` muss HTTP 204 liefern.
4. Eine neue Sandbox-Testzahlung auslösen. In der Inbox drei neue Ereignisse
   prüfen. Eine Wiederholung für eine Event-ID muss HTTP 204 liefern und die
   Anzahl der Zeilen unverändert lassen. Eine DB-Störung soll HTTP 503
   auslösen und Stripe zur Wiederholung veranlassen.
   [Stripe-Webhooks lokal testen](https://docs.stripe.com/webhooks#test-locally-without-a-registered-url)

```sh
stripe listen --all-snapshot --forward-to http://127.0.0.1:8790/webhooks/stripe \
  --events checkout.session.completed,checkout.session.async_payment_succeeded,checkout.session.async_payment_failed,checkout.session.expired,invoice.paid,invoice.payment_failed,customer.subscription.created,customer.subscription.updated,customer.subscription.deleted
```

## Produktionsvoraussetzungen

- Core-Billing mit eigener IAM-Prüfung, mandantengebundenen Billing-Accounts,
  Angebotsrevisionen umsetzen. Das Plugin speichert bereits vor dem
  ersten Zahlungsaufruf Formular, Konto und Idempotency-Key. Die statische
  Zuordnung in der Konfiguration ersetzt keine Berechtigungsprüfung im Core. Bei unklarem Ausgang nach dem bestätigten
  Stripe-Idempotenzfenster zuerst den Vorgang abgleichen.
  [Stripe-Idempotenz](https://docs.stripe.com/api/idempotent_requests)
- Billing-Worker ergänzen. Er liest den aktuellen Zustand bei Stripe,
  gleicht Konto, Kunde, Tarif, Verkaufsmodus und Rechnungsland ab und
  schreibt die Freischaltung transaktional und idempotent. Der Erhalt von
  `checkout.session.completed` allein löst keine Freischaltung aus.
  Wiederholung, ungeordnete Zustellung, Abbruch, Kündigung, fehlgeschlagene
  Erneuerung und Grace Period separat abnehmen.
  [Stripe Checkout Fulfillment](https://docs.stripe.com/payments/checkout/fulfillment)
- Rechnungsland vor einer Zahlungsbestätigung nachweislich durchsetzen.
  Die eingebaute Checkout-Adressabfrage allein ist kein Nachweis. Erst nach
  kontospezifischer Freigabe und expliziter Operatorentscheidung Live-IDs
  und eigene Live-Secrets einführen. Angebotsabschaltung für neue Checkouts
  muss Webhook-Verarbeitung und Bestandsabos erlauben.
- Verkaufende Rechtseinheit, Umsatzsteuerstatus, freigegebene Länder und
  Tarife bestätigen. Pilot und Supportversand benötigen jeweils Dominiks
  Freigabe.

## Norman-Abnahme

Zuerst in Norman das passende Unternehmen und das Bankkonto prüfen.
Unter **Konto → Kontoeinstellungen → Integrationen** schauen, ob
**Stripe-Buchhaltung** bereits verbunden ist. Wenn eine Verbindung fehlt,
Norman aus dem Stripe Marketplace installieren und den Zugriff in Stripe
prüfen. Mit **Jetzt importieren** einen Probeimport starten. Danach erst
täglichen Import aktivieren. Vor Freigabe einer Verbindung mit dem echten
Buchhaltungskonto separat prüfen, ob der gewählte Stripe-Account und
Importzeitraum passen. Für Norman-Direktrechnungen mit Zahlungslink gibt es
eine eigene Stripe-Verbindung in den Rechnungseinstellungen.
[Norman-Integrationen](https://norman.finance/de/hilfe-center/integrationen-verbinden)

Beim autorisierten Pilotmonat Link-Kundenrechnung, Stripe-Self-Billing-Beleg,
Stripe-Gebühren und Managed-Payments-Gebühren, einbehaltene Umsatzsteuer,
Erstattungen und Bankauszahlung abgleichen. Prüfen, welche Nachweise Norman
als Beleg übernimmt und welche manuell ergänzt werden müssen. Bankauszahlung
und Link-Rechnung dürfen keinen doppelten Umsatz erzeugen.
[Stripe-MoR-Belege](https://support.stripe.com/questions/which-invoices-will-i-receive-for-managed-payments-transactions?locale=en-GB)

## Entwurf für Stripe Support

> Hello Stripe Managed Payments team,
>
> We are preparing fixed monthly subscriptions for Spitzli Cloud. Could
> you confirm eligibility for automated app hosting, VPS, S3-compatible
> object storage and automatically provisioned managed Kubernetes?
> Separately, what approval and documentation do you require for resale of
> upstream VPS or dedicated servers where we have contractual resale rights?
>
> Could you confirm how manual setup or support add-ons affect eligibility,
> and whether usage billing through Stripe Meters or Metronome is supported
> for each eligible product? Which controls can reliably restrict the
> invoice country before payment in hosted Checkout?
>
> Could you share a sample EU B2B invoice with a validated VAT ID and
> information on available structured invoice formats? Please also clarify
> what tax registration information the seller must supply and how the
> monthly self-billing documents are issued.

## Laufende Konfiguration über die private API

Bei aktivem Billing zusätzlich die Migrationen 0002 bis 0004 anwenden.
Die Dienstrolle benötigt SELECT und INSERT auf
`stripe_inbox.configuration`. Ein Dienstprozess verwaltet eine Installation
mit eigener PostgreSQL-Datenbank. Nach dem ersten Start ist die neueste
Datenbankrevision maßgeblich. Eine nachträgliche YAML-Änderung ersetzt die
gespeicherte Konfiguration nicht.

`GET /billing/describe` liefert die Eingabeformate. Die verfügbaren
Schlüsselreferenzen stehen in `GET /billing/status` unter `credential_sets`.
Zur Bearbeitung `GET /billing/configuration` laden und das ganze Dokument
mit unveränderter Revision über `PUT /billing/configuration` zurückgeben.
Beispiel für einen direkten Testaccount mit bereits gemountetem Profil
`second`. Alle Adressen und IDs sind Testwerte.

```json
{
  "revision": 2,
  "account": "acct_SECOND",
  "credentials": "second",
  "connect": null,
  "customers": {"10001": "cus_SECOND"},
  "offers": [],
  "catalog": {
    "success_url": "https://console.example.org/account/success",
    "cancel_url": "https://console.example.org/account",
    "invoice_countries": ["DE"],
    "buyer_kinds": ["consumer"]
  },
  "portal_return_url": "https://console.example.org/account",
  "portal_configuration": null
}
```

Für den Wechsel zurück zu Connect ein Profil mit `connected: true`, passendem
Konto und dem folgenden Block im selben Dokument verwenden.

```json
{
  "connect": {
    "client_id": "ca_SANDBOX",
    "redirect_uri": "https://operator.example.org/plugins/stripe/connect/oauth/callback"
  }
}
```

Eine verbundene OAuth-Anwendung vor einem Kontowechsel oder einer Änderung
der Client-ID ausdrücklich trennen. Jede Revision verwirft angefangene
Anmeldevorgänge. Anschließend den Status erneut laden. Checkout und Portal
haben je Konto eigene Schalter und eine eigene Revision. Bei einem neuen
Konto starten beide ausgeschaltet. Beim Wechsel die passende Zustellung
in Stripe und die Kontobindungen separat prüfen. Der laufende Adapter
bedient immer nur ein aktives Konto. Für dauerhaft parallel zu betreuende
Konten jeweils eigene Installationen verwenden.

Die Abfrage `POST /billing/reconcile` benötigt die beim Checkout gespeicherten
Felder. Beispiel für eine bereits bestätigte Session-ID.

```json
{
  "billing_account": "10001",
  "attempt_key": "checkout_example_0001",
  "session_id": "cs_test_EXAMPLE"
}
```

Die Abfrage liest den gespeicherten Auftrag, die Stripe-Session, das Abo
und die letzte Rechnung. Auch nach Entfernung eines Tarifs oder Abschaltung
des Katalogs bleibt der Abgleich innerhalb des ursprünglichen, autorisierten
Stripe-Kontos möglich. Bei `status=open` ist der Checkout noch offen.
`subscription_status=canceled` bezeichnet ein beendetes Abo.
Für die Freischaltung muss Billing die aktuelle Bestätigung auswerten.
Ein früherer Zahlungserfolg alleine reicht nicht.

## Betrieb mit dem Billing-Plugin

Bei gemeinsamer Nutzung ist der Stripe-Dienst der Zahlungsanbieter für den
Payment-Vertrag 1.0.0. Der Katalog ordnet Stripe-Produkte und Preise zu.
Einen kaufbaren Cloud-Tarif mit Leistungen, Quoten und Providerbindung
veröffentlicht ausschließlich das Billing-Plugin. Die Zuordnung alleine
berechtigt zu keiner Nutzung.

Im Stripe-Dienst am YAML-Root `billing_service_token_file` setzen und dieselbe
private Datei als `providers.stripe.token_file` im Billing-Dienst einbinden.
Ein eigener Token aus 32 zufälligen Bytes in 64 kleingeschriebenen
Hexzeichen ist erforderlich. Das Betreiber-Panel verwendet weiterhin seinen
separaten Operator-Token. Im Stripe-Status muss `billing_managed` wahr sein.
Ohne Diensttoken bleibt die unabhängige Sandbox mit ihren bisherigen
Operator-Funktionen verfügbar.

Mit Diensttoken darf nur Billing eine Kündigung zum Periodenende beauftragen.
Bei `POST /billing/cancel` wird der gespeicherte Checkout mit der aktuellen
Stripe-Session, dem Kunden und dem Providerpreis abgeglichen. Der Dienst
entnimmt die Abo-ID der verifizierten Antwort und sendet ausschließlich
`cancel_at_period_end=true`. Der Operator darf den Vorgang nicht direkt
auslösen. Die Rückmeldung bestätigt die Vormerkung. Erst ein nachfolgender
Abgleich mit dem tatsächlichen Abozustand beendet den Zugriff.

## Tarifwechsel am Periodenende

Nur der Billing-Dienst darf `POST /billing/change_plan` ausführen.
Die [Beispielanfrage](../README.md#change-a-direct-monthly-plan-at-renewal)
enthält den ursprünglichen Auftrag und die neue Providerzuordnung mit
bestätigter Währung und Betrag. Die Sandbox-Implementierung akzeptiert
ein einzelnes, aktives und bezahltes monatliches Direktabo. Die
Währung bleibt unverändert. Abos mit Managed Payments, bereits vorgemerkter
Kündigung, fremden Zeitplänen, Mengenänderungen, Rabatt- oder komplexen
Steuerregeln bleiben gesperrt.

Der Dienst speichert den Auftrag vor dem ersten schreibenden Zugriff.
Er übernimmt das bestehende Abo über
[from_subscription](https://docs.stripe.com/api/subscription_schedules/create)
und prüft Inhaber, Preis, Menge und laufende Phase. Der neue Preis gilt
für die Folgephase. Für den Wechsel sind anteilige Abrechnungen deaktiviert.
Nach dem ersten Monat des Folgetarifs endet der Zeitplan mit `release`.
Das Abo bleibt bestehen. Eine erneute Checkout-Session wird nicht erzeugt.
Die reguläre Folgerechnung ist weiterhin fällig.

Bei unklarem Ausgang denselben Auftrag mit unveränderter Vorgangs-ID
wiederholen. Nach Ablauf des Wiederholungsfensters oder bei einem
unerwarteten Zeitplan den Providerstatus manuell prüfen. Ein unterbrochener
Ablauf kann bereits einen Zeitplan bei Stripe hinterlassen. Weder fremde
Phasen überschreiben noch das Abo erneut anlegen.

Beim Abgleich bleibt die alte Revision bis zur beobachteten Folgeperiode
maßgeblich. Stimmen die neue Preis-ID, Rechnungsposition, Abo-ID, der
Zeitraum oder der bezahlte Betrag nicht überein, bleibt die neue
Freischaltung aus. Die lokale Prüfung verwendet eine simulierte Stripe-API.
Eine reale Sandbox-Prüfung mit [Subscription Schedules](https://docs.stripe.com/billing/subscriptions/subscription-schedules)
und einer Test Clock steht noch aus.
