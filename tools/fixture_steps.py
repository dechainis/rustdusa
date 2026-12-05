#!/usr/bin/env python3
"""Adds, through Medusa's own API, the rows the recorded cases need to exist with fixed ids:
a customer with an account and addresses, carts in several states, a completed order and a
secret API key (its raw token is printed once, as Medusa answers it only on creation).

  tools/fixture_steps.py http://127.0.0.1:9400 <publishable key>

Run once against a Medusa on the seeded database (seed.ts, then seed-extra.ts), before dumping
it to rust/fixtures/ (see tools/make-fixture.sh). Prints the ids it created.
"""
import json
import sys
import urllib.error
import urllib.request

BASE, PK = sys.argv[1], sys.argv[2]


def call(method, path, body=None, token=None):
    headers = {"x-publishable-api-key": PK, "content-type": "application/json"}
    if token:
        headers["authorization"] = f"Bearer {token}"
    req = urllib.request.Request(BASE + path, data=json.dumps(body).encode() if body is not None else None,
                                 method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return json.loads(r.read())
    except urllib.error.HTTPError as e:
        sys.exit(f"{method} {path}: {e.code} {e.read().decode()[:400]}")


region = call("GET", "/store/regions")["regions"][0]
products = call("GET", f"/store/products?region_id={region['id']}&limit=20")["products"]
variant = {p["handle"]: p["variants"][0]["id"] for p in products}
address = {"first_name": "Ana", "last_name": "Paz", "address_1": "Calle 1", "city": "Berlin",
           "country_code": "de", "postal_code": "10115", "phone": "+49 30 000000"}

# A customer with an account.
login = {"email": "ana@example.com", "password": "correct horse battery"}
registration = call("POST", "/auth/customer/emailpass/register", login)["token"]
customer = call("POST", "/store/customers", {"email": login["email"], "first_name": "Ana", "last_name": "Paz"},
                registration)["customer"]
token = call("POST", "/auth/customer/emailpass", login)["token"]
call("POST", "/store/customers/me/addresses", {**address, "address_name": "Home", "is_default_shipping": True}, token)
call("POST", "/store/customers/me/addresses",
     {"address_name": "Work", "address_1": "Platz 2", "city": "Hamburg", "country_code": "de"}, token)

# Cart 1: empty. Cart 2: two items. Cart 3: items, email, address and a shipping method.
empty = call("POST", "/store/carts", {"region_id": region["id"]})["cart"]
items = call("POST", "/store/carts", {"region_id": region["id"]})["cart"]
call("POST", f"/store/carts/{items['id']}/line-items", {"variant_id": variant["t-shirt"], "quantity": 2})
call("POST", f"/store/carts/{items['id']}/line-items", {"variant_id": variant["gift-wrap"], "quantity": 1})


def ready_cart(email):
    cart = call("POST", "/store/carts", {"region_id": region["id"]})["cart"]
    call("POST", f"/store/carts/{cart['id']}/line-items", {"variant_id": variant["sweatshirt"], "quantity": 1})
    call("POST", f"/store/carts/{cart['id']}/line-items", {"variant_id": variant["shorts"], "quantity": 3})
    call("POST", f"/store/carts/{cart['id']}", {"email": email, "shipping_address": address, "billing_address": address})
    options = call("GET", f"/store/shipping-options?cart_id={cart['id']}")["shipping_options"]
    call("POST", f"/store/carts/{cart['id']}/shipping-methods", {"option_id": options[0]["id"]})
    return cart


ready = ready_cart("shopper@example.com")

# An order: a ready cart, paid with the system provider, completed.
paid = ready_cart("buyer@example.com")
collection = call("POST", "/store/payment-collections", {"cart_id": paid["id"]})["payment_collection"]
call("POST", f"/store/payment-collections/{collection['id']}/payment-sessions", {"provider_id": "pp_system_default"})
done = call("POST", f"/store/carts/{paid['id']}/complete", {})
order = done.get("order") or {}

# A secret API key, created by the admin user `tools/make-fixture.sh` adds with `medusa user`.
admin = call("POST", "/auth/user/emailpass", {"email": "admin@example.com", "password": "admin password 1"})["token"]
secret = call("POST", "/admin/api-keys", {"title": "Admin Secret Key", "type": "secret"}, admin)["api_key"]

# A cart for the promotion cases: one item, so each request makes at most one adjustment (two
# made in one millisecond get ULIDs whose order differs between runs).
kraft = [v["id"] for p in products if p["handle"] == "gift-wrap" for v in p["variants"] if v["sku"] == "WRAP-KRAFT"][0]
promo = call("POST", "/store/carts", {"region_id": region["id"], "metadata": {"fixture": "promotions"},
                                      "items": [{"variant_id": kraft, "quantity": 4}]})["cart"]

print(json.dumps({
    "region": region["id"], "customer": customer["id"], "cart_empty": empty["id"], "cart_items": items["id"],
    "cart_ready": ready["id"], "cart_completed": paid["id"], "order": order.get("id"), "complete_type": done.get("type"),
    "secret_key": secret["id"], "secret_token": secret["token"], "cart_promotions": promo["id"],
}, indent=1))
