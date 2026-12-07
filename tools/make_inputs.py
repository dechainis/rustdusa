#!/usr/bin/env python3
"""Writes rust/inputs/*.jsonl, the requests `tools/record.sh` records, from the fixture's ids:

  reads.jsonl    every path of scenarios/reads-store.txt
  account.jsonl  the logged-in customer's reads, with a long-lived token for the fixture customer
  carts.jsonl    a cart read with many `fields`
  items.jsonl    adding line items: the cases answered in Rust and the ones left to Medusa
  writes.jsonl   single write requests on rows of the fixture (a cart, an address, a login)
  zz-auth.jsonl  customer login, registration and token refresh, with emails of its own
  zz-auth2.jsonl  password reset and update, sessions, with emails of its own
  zz-cart-update.jsonl  updating a cart (email, metadata), after the chain above
  zz-taxes-addresses.jsonl  cart addresses and tax lines, after all of the above
  zz-store-shipping-methods.jsonl  choosing a shipping method, after the chain above
  zzzz-store-taxes-rates.jsonl  tax lines with rates, on a cart of its own
  zzz-customer-writes.jsonl  the logged-in customer's updates and addresses, recorded last
  zzz-customer-writes.jsonl  the logged-in customer's updates and addresses
  zzzz-store-promotions.jsonl  cart promotion codes, on a cart of their own, recorded last
  zzzzzz-admin-pricing.jsonl  admin writes of promotions, campaigns and price lists, last

The ids are read from the template database (tools/db.py load), so run it after the fixture
changes. The token is signed with the reference Medusa's default JWT secret.
"""
import base64
import hashlib
import hmac
import json
import os
import re
import subprocess

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PG = os.environ.get("RUSTDUSA_PG_CONTAINER", "rustdusa-pg")


def sql(q):
    out = subprocess.run(["docker", "exec", PG, "psql", "-U", "postgres", "-d", os.environ.get("RUSTDUSA_TEMPLATE", "rustdusa_fixture"), "-AtX", "-c", q],
                         capture_output=True, text=True, check=True)
    return out.stdout.strip().split("\n")[0]


def first(table, where="true"):
    return sql(f"select id from {table} where deleted_at is null and {where} order by id limit 1")


def jwt(claims, secret="supersecret"):
    enc = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
    head = enc(json.dumps({"alg": "HS256", "typ": "JWT"}, separators=(",", ":")).encode())
    body = enc(json.dumps(claims, separators=(",", ":")).encode())
    sig = hmac.new(secret.encode(), f"{head}.{body}".encode(), hashlib.sha256).digest()
    return f"{head}.{body}.{enc(sig)}"


V = {
    "PK": sql("select token from api_key where type = 'publishable' and deleted_at is null order by id limit 1"),
    "REGION": first("region"),
    "CATEGORY": first("product_category", "parent_category_id is not null and is_active"),
    "TAG": first("product_tag"),
    "TYPE": first("product_type"),
    "OPTION": first("product_option"),
    "CUSTOMER": first("customer", "has_account"),
    "ADDRESS": first("customer_address"),
    "CART_EMPTY": first("cart", "email is null and not exists (select 1 from cart_line_item i where i.cart_id = cart.id)"),
    "CART_ITEMS": first("cart", "email is null and exists (select 1 from cart_line_item i where i.cart_id = cart.id)"),
    "CART_READY": first("cart", "email = 'shopper@example.com'"),
    "CART_DONE": first("cart", "completed_at is not null"),
    "ORDER": first('"order"'),
    "VARIANT": sql("select v.id from product_variant v join product p on p.id = v.product_id where p.handle = 'shorts' order by v.id limit 1"),
}
V["VARIANT_WRAP"] = sql("select v.id from product_variant v join product p on p.id = v.product_id where p.handle = 'gift-wrap' order by v.id limit 1")
V["VARIANT_DRAFT"] = sql("select v.id from product_variant v join product p on p.id = v.product_id where p.handle = 'draft-cap' order by v.id limit 1")
V["ITEM"] = first("cart_line_item", f"cart_id = '{V['CART_ITEMS']}'")
identity = sql(f"select id from auth_identity where app_metadata->>'customer_id' = '{V['CUSTOMER']}'")
V["TOKEN"] = jwt({
    "actor_id": V["CUSTOMER"], "actor_type": "customer", "auth_identity_id": identity, "auth_provider": "emailpass",
    "mfa_enabled": False, "mfa_challenge_completed_at": None, "app_metadata": {"customer_id": V["CUSTOMER"]},
    "user_metadata": {}, "iat": 1796400000, "exp": 4102444800,
})
KEY = {"x-publishable-api-key": V["PK"]}
AUTH = {**KEY, "authorization": f"Bearer {V['TOKEN']}"}


def fill(text):
    return re.sub(r"\$\{(\w+)\}", lambda m: V[m.group(1)], text)


def write(name, cases):
    seen = set()
    with open(os.path.join(ROOT, "rust/inputs", name), "w") as f:
        for i, (label, method, path, headers, body) in enumerate(cases):
            slug = re.sub(r"[^a-z0-9]+", "-", label.lower()).strip("-")[:60]
            case = f"{name.split('.')[0]}-{i + 1:03d}-{slug}"
            assert case not in seen
            seen.add(case)
            entry = {"name": case, "method": method, "path": fill(path), "headers": headers}
            if body is not None:
                entry["headers"] = {**headers, "content-type": "application/json"}
                entry["body"] = fill(json.dumps(body))
            f.write(json.dumps(entry) + "\n")
    print(f"{name}: {len(cases)} requests")


reads = []
for line in open(os.path.join(ROOT, "scenarios/reads-store.txt")):
    line = line.strip()
    if line and not line.startswith("#"):
        reads.append((line.split("?")[0].replace("/store/", "") + " " + line.split("?")[-1][:30], "GET", line, KEY, None))
write("reads.jsonl", reads)

write("account.jsonl", [
    ("me", "GET", "/store/customers/me", AUTH, None),
    ("me fields", "GET", "/store/customers/me?fields=id,email,*addresses", AUTH, None),
    ("me no token", "GET", "/store/customers/me", KEY, None),
    ("me bad token", "GET", "/store/customers/me", {**KEY, "authorization": "Bearer nope"}, None),
    ("addresses", "GET", "/store/customers/me/addresses", AUTH, None),
    ("addresses page", "GET", "/store/customers/me/addresses?limit=1&offset=1&fields=city", AUTH, None),
    ("address", "GET", "/store/customers/me/addresses/${ADDRESS}", AUTH, None),
    ("address missing", "GET", "/store/customers/me/addresses/cuaddr_missing", AUTH, None),
    ("orders", "GET", "/store/orders", AUTH, None),
    ("order", "GET", "/store/orders/${ORDER}", AUTH, None),
])

cart_fields = [
    "id,email",
    "id,total",
    "id,total,*items",
    "%2Bitems.total,%2Bitems.subtotal,%2Bitems.tax_total,%2Bitems.original_total,%2Bitems.discount_total",
    "%2Bshipping_methods.total,%2Bshipping_methods.subtotal,%2Bshipping_methods.original_total",
    "*items,*items.tax_lines,*items.adjustments",
    "id,items.title,items.unit_price,items.quantity,shipping_methods.amount",
    "id,subtotal,shipping_methods.amount",
    "*customer,*region",
    "id,*promotions",
    "id,*payment_collection",
    "-items,-shipping_methods",
    "-total,-subtotal",
    "id,item_discount_total,credit_line_total",
    "*shipping_address,*billing_address",
    "id,*items.product,*items.variant",
    "id,items.product.title,items.variant.sku",
    "%2Bitems.product.handle,%2Bitems.variant.title",
    "*credit_lines,%2Bmetadata",
    "id,raw_total",
    "*sales_channel",
    "id,total,*shipping_methods",
    "id,*items,*shipping_methods",
    "id,shipping_methods.tax_lines.rate,items.tax_lines.rate,items.adjustments.amount",
]
write("carts.jsonl", [
    (f"{name} {fields}", "GET", f"/store/carts/${{{var}}}?fields={fields}", KEY, None)
    for var, name in (("CART_READY", "ready"), ("CART_DONE", "done"))
    for fields in cart_fields
] + [("empty no totals", "GET", "/store/carts/${CART_EMPTY}?fields=id,email,*items", KEY, None)])

line = lambda variant, quantity: {"variant_id": "${" + variant + "}", "quantity": quantity}
write("items.jsonl", [
    ("add to cart with items", "POST", "/store/carts/${CART_ITEMS}/line-items", KEY, line("VARIANT", 2)),
    ("add unmanaged variant", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY, line("VARIANT_WRAP", 3)),
    ("add same variant again", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY, line("VARIANT_WRAP", 1)),
    ("add with fields", "POST", "/store/carts/${CART_ITEMS}/line-items?fields=id,total,*items", KEY, line("VARIANT_WRAP", 1)),
    ("add to cart with address", "POST", "/store/carts/${CART_READY}/line-items", KEY, line("VARIANT_WRAP", 1)),
    ("add to completed cart", "POST", "/store/carts/${CART_DONE}/line-items", KEY, line("VARIANT_WRAP", 1)),
    ("add draft product", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY, line("VARIANT_DRAFT", 1)),
    ("add zero", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY, line("VARIANT", 0)),
    ("add fraction", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY, line("VARIANT", 1.5)),
    ("add too many", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY, line("VARIANT", 5000000)),
    ("add to missing cart", "POST", "/store/carts/cart_missing/line-items", KEY, line("VARIANT", 1)),
    ("add with metadata", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY,
     {"variant_id": "${VARIANT}", "quantity": 1, "metadata": {"gift": True}}),
])

address = {"first_name": "Ana", "last_name": "Paz", "address_1": "Weg 3", "city": "Munich", "country_code": "de"}
write("writes.jsonl", [
    ("cart read empty", "GET", "/store/carts/${CART_EMPTY}", KEY, None),
    ("cart read items", "GET", "/store/carts/${CART_ITEMS}", KEY, None),
    ("cart read ready", "GET", "/store/carts/${CART_READY}", KEY, None),
    ("cart read completed", "GET", "/store/carts/${CART_DONE}", KEY, None),
    ("cart read missing", "GET", "/store/carts/cart_missing", KEY, None),
    ("shipping options", "GET", "/store/shipping-options?cart_id=${CART_READY}", KEY, None),
    ("payment providers", "GET", "/store/payment-providers?region_id=${REGION}", KEY, None),
    ("cart create", "POST", "/store/carts", KEY, {"region_id": "${REGION}"}),
    ("cart create with item", "POST", "/store/carts", KEY,
     {"region_id": "${REGION}", "items": [{"variant_id": "${VARIANT}", "quantity": 2}]}),
    ("cart add item", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY, {"variant_id": "${VARIANT}", "quantity": 1}),
    ("cart change quantity", "POST", "/store/carts/${CART_ITEMS}/line-items/${ITEM}", KEY, {"quantity": 5}),
    ("cart set email", "POST", "/store/carts/${CART_ITEMS}", KEY, {"email": "new@example.com"}),
    ("cart remove item", "DELETE", "/store/carts/${CART_ITEMS}/line-items/${ITEM}", KEY, None),
    ("cart add item missing variant", "POST", "/store/carts/${CART_EMPTY}/line-items", KEY,
     {"variant_id": "variant_missing", "quantity": 1}),
    ("login", "POST", "/auth/customer/emailpass", KEY, {"email": "ana@example.com", "password": "correct horse battery"}),
    ("login wrong password", "POST", "/auth/customer/emailpass", KEY, {"email": "ana@example.com", "password": "nope"}),
    ("register", "POST", "/auth/customer/emailpass/register", KEY, {"email": "new@example.com", "password": "another one"}),
    ("customer update", "POST", "/store/customers/me", AUTH, {"phone": "+49 30 111111"}),
    ("address create", "POST", "/store/customers/me/addresses", AUTH, address),
    ("address update", "POST", "/store/customers/me/addresses/${ADDRESS}", AUTH, {"city": "Potsdam"}),
    ("address delete", "DELETE", "/store/customers/me/addresses/${ADDRESS}", AUTH, None),
])

# zz-cart-items.jsonl: changing and removing line items. Recorded after the other files (one reset
# for all), so it sees their writes: the fixture's cart with items then has an email, its T-shirt
# item is deleted (writes) and its gift wrap item holds 2 (items). Only fixture items are used:
# an item added during the run has an id no input can name.
V["ITEM_WRAP"] = first("cart_line_item", f"cart_id = '{V['CART_ITEMS']}' and variant_id = '{V['VARIANT_WRAP']}'")
V["ITEM_READY"] = first("cart_line_item", f"cart_id = '{V['CART_READY']}'")
V["ITEM_DONE"] = first("cart_line_item", f"cart_id = '{V['CART_DONE']}'")
item_path = "/store/carts/${CART_ITEMS}/line-items/${ITEM_WRAP}"
write("zz-cart-items.jsonl", [
    ("change quantity", "POST", item_path, KEY, {"quantity": 3}),
    ("change quantity with fields", "POST", item_path + "?fields=id,total,*items", KEY, {"quantity": 4}),
    ("same quantity", "POST", item_path, KEY, {"quantity": 4}),
    ("change raw totals", "POST", item_path + "?fields=id,raw_total", KEY, {"quantity": 5}),
    ("change with metadata", "POST", item_path, KEY, {"quantity": 6, "metadata": {"gift": True}}),
    ("change fraction", "POST", item_path, KEY, {"quantity": 1.5}),
    ("change negative", "POST", item_path, KEY, {"quantity": -1}),
    ("change without quantity", "POST", item_path, KEY, {}),
    ("change no key", "POST", item_path, {}, {"quantity": 6}),
    ("change missing item", "POST", "/store/carts/${CART_ITEMS}/line-items/cali_missing", KEY, {"quantity": 2}),
    ("change item of other cart", "POST", "/store/carts/${CART_ITEMS}/line-items/${ITEM_READY}", KEY, {"quantity": 2}),
    ("change deleted item", "POST", "/store/carts/${CART_ITEMS}/line-items/${ITEM}", KEY, {"quantity": 2}),
    ("change missing cart", "POST", "/store/carts/cart_missing/line-items/${ITEM_WRAP}", KEY, {"quantity": 2}),
    ("change on cart with address", "POST", "/store/carts/${CART_READY}/line-items/${ITEM_READY}", KEY, {"quantity": 2}),
    ("change on completed cart", "POST", "/store/carts/${CART_DONE}/line-items/${ITEM_DONE}", KEY, {"quantity": 2}),
    ("change to zero on cart with address", "POST", "/store/carts/${CART_READY}/line-items/${ITEM_READY}", KEY, {"quantity": 0}),
    ("remove missing item", "DELETE", "/store/carts/${CART_ITEMS}/line-items/cali_missing", KEY, None),
    ("remove item of other cart", "DELETE", "/store/carts/${CART_ITEMS}/line-items/${ITEM_DONE}", KEY, None),
    ("remove item with fields", "DELETE", item_path + "?fields=id,total,*items", KEY, None),
    ("remove item again", "DELETE", item_path, KEY, None),
    ("read after remove", "GET", "/store/carts/${CART_ITEMS}?fields=id,total,*items", KEY, None),
])

# Customer auth (rust/app/src/auth_routes.rs). Its own emails, so these cases do not depend on what
# the files before it leave; the long-lived fixture token is refreshed as it is.
creds = lambda email, password: {"email": email, "password": password}
write("zz-auth.jsonl", [
    ("register", "POST", "/auth/customer/emailpass/register", KEY, creds("zz-auth-1@example.com", "nine green owls")),
    ("register again same password", "POST", "/auth/customer/emailpass/register", KEY,
     creds("zz-auth-1@example.com", "nine green owls")),
    ("register again other password", "POST", "/auth/customer/emailpass/register", KEY,
     creds("zz-auth-1@example.com", "ten green owls")),
    ("register existing customer", "POST", "/auth/customer/emailpass/register", KEY,
     creds("ana@example.com", "correct horse battery")),
    ("register no password", "POST", "/auth/customer/emailpass/register", KEY, {"email": "zz-auth-2@example.com"}),
    ("login without customer", "POST", "/auth/customer/emailpass", KEY, creds("zz-auth-1@example.com", "nine green owls")),
    ("login wrong password", "POST", "/auth/customer/emailpass", KEY, creds("zz-auth-1@example.com", "nine green owl")),
    ("login unknown email", "POST", "/auth/customer/emailpass", KEY, creds("zz-auth-0@example.com", "nine green owls")),
    ("login empty password", "POST", "/auth/customer/emailpass", KEY, creds("zz-auth-1@example.com", "")),
    ("login with query", "POST", "/auth/customer/emailpass?x=1", KEY, creds("zz-auth-1@example.com", "nine green owls")),
    ("login with cookie", "POST", "/auth/customer/emailpass", {**KEY, "cookie": "connect.sid=s%3Anone.x"},
     creds("zz-auth-1@example.com", "nine green owls")),
    ("login user actor", "POST", "/auth/user/emailpass", KEY, creds("zz-auth-1@example.com", "nine green owls")),
    ("refresh", "POST", "/auth/token/refresh", AUTH, None),
    ("refresh no token", "POST", "/auth/token/refresh", KEY, None),
    ("session", "POST", "/auth/session", AUTH, None),
    ("session delete", "DELETE", "/auth/session", KEY, None),
])

# zz-store-reads.jsonl: every path of scenarios/reads-store-2.txt (return reasons, one product,
# product variants), then the logged-in customer's orders. Named zz- so it records after the
# files above (one reset for all); none of these reads depends on what those write. The fixture
# has no return reason: the list is empty and the id is one that does not exist.
V.update({
    "RETURN_REASON": first("return_reason", "parent_return_reason_id is null") or "rr_01NOTINFIXTURE",
    "PRODUCT": sql("select id from product where handle = 'shorts'"),
    "PRODUCT_WRAP": sql("select id from product where handle = 'gift-wrap'"),
    "PRODUCT_SHIRT": sql("select id from product where handle = 't-shirt'"),
    "DRAFT": sql("select id from product where handle = 'draft-cap'"),
})
store_reads = []
for line in open(os.path.join(ROOT, "scenarios/reads-store-2.txt")):
    line = line.strip()
    if line and not line.startswith("#"):
        store_reads.append((line.split("?")[0].replace("/store/", "") + " " + line.split("?")[-1][:30], "GET", line, KEY, None))
write("zz-store-reads.jsonl", store_reads + [
    ("orders none", "GET", "/store/orders", AUTH, None),
    ("orders page", "GET", "/store/orders?limit=5&offset=2&fields=id,total,*items", AUTH, None),
    ("orders filtered", "GET", "/store/orders?status=pending", AUTH, None),
    ("orders no token", "GET", "/store/orders", KEY, None),
    ("order by id", "GET", "/store/orders/${ORDER}", KEY, None),
    ("product logged in", "GET", "/store/products/${PRODUCT}?fields=id,title", AUTH, None),
    ("variant logged in", "GET", "/store/product-variants/${VARIANT}?fields=id,title", AUTH, None),
])

# Updating a cart (POST /store/carts/:id). Runs after writes.jsonl, so the fixture carts are as
# that chain left them: CART_EMPTY holds items but no email or customer.
write("zz-cart-update.jsonl", [
    ("metadata set", "POST", "/store/carts/${CART_EMPTY}", KEY,
     {"metadata": {"source": "ads", "visits": 2, "tags": ["a", "b"]}}),
    ("metadata merge", "POST", "/store/carts/${CART_EMPTY}", KEY, {"metadata": {"visits": 3, "source": ""}}),
    ("metadata unchanged", "POST", "/store/carts/${CART_EMPTY}", KEY, {"metadata": {"visits": 3}}),
    ("metadata with fields", "POST", "/store/carts/${CART_EMPTY}?fields=id,metadata,updated_at", KEY,
     {"metadata": {"note": "gift"}}),
    ("metadata empty", "POST", "/store/carts/${CART_EMPTY}", KEY, {"metadata": {}}),
    ("metadata fraction", "POST", "/store/carts/${CART_EMPTY}", KEY, {"metadata": {"ratio": 1.5}}),
    ("metadata remove fraction", "POST", "/store/carts/${CART_EMPTY}", KEY, {"metadata": {"ratio": ""}}),
    ("email new", "POST", "/store/carts/${CART_EMPTY}?fields=id,email,customer_id,*customer", KEY,
     {"email": "Second.Shopper@Example.com", "metadata": {"step": "email"}}),
    ("email again", "POST", "/store/carts/${CART_EMPTY}", KEY, {"email": "second.shopper@example.com"}),
    ("metadata with customer", "POST", "/store/carts/${CART_EMPTY}", KEY, {"metadata": {"after": True}}),
    ("email invalid", "POST", "/store/carts/${CART_EMPTY}", KEY, {"email": "not-an-email"}),
    ("unknown field", "POST", "/store/carts/${CART_EMPTY}", KEY, {"foo": 1}),
    ("same region", "POST", "/store/carts/${CART_ITEMS}", KEY, {"region_id": "${REGION}"}),
    ("promo codes empty", "POST", "/store/carts/${CART_ITEMS}", KEY, {"promo_codes": []}),
    ("completed cart", "POST", "/store/carts/${CART_DONE}", KEY, {"metadata": {"late": "yes"}}),
    ("missing cart", "POST", "/store/carts/cart_missing", KEY, {"metadata": {"a": "b"}}),
])

# Checkout reads: shipping options for a cart and payment providers for a region, answered in
# Rust, and the variants left to Medusa (fields, pages, bad parameters, no key).
so = "/store/shipping-options?cart_id="
pp = "/store/payment-providers?region_id="
write("zz-shipping-options.jsonl", [
    ("options cart with address", "GET", so + "${CART_READY}", KEY, None),
    ("options cart with items", "GET", so + "${CART_ITEMS}", KEY, None),
    ("options empty cart", "GET", so + "${CART_EMPTY}", KEY, None),
    ("options completed cart", "GET", so + "${CART_DONE}", KEY, None),
    ("options for returns", "GET", so + "${CART_READY}&is_return=true", KEY, None),
    ("options not for returns", "GET", so + "${CART_ITEMS}&is_return=false", KEY, None),
    ("options missing cart", "GET", so + "cart_missing", KEY, None),
    ("options with fields", "GET", so + "${CART_READY}&fields=%2Bmetadata", KEY, None),
    ("options with limit", "GET", so + "${CART_READY}&limit=1", KEY, None),
    ("options bad is_return", "GET", so + "${CART_READY}&is_return=yes", KEY, None),
    ("options no cart", "GET", "/store/shipping-options", KEY, None),
    ("options no key", "GET", so + "${CART_READY}", {}, None),
    ("providers", "GET", pp + "${REGION}", KEY, None),
    ("providers fields enabled", "GET", pp + "${REGION}&fields=is_enabled", KEY, None),
    ("providers fields minus enabled", "GET", pp + "${REGION}&fields=-is_enabled", KEY, None),
    ("providers page", "GET", pp + "${REGION}&limit=1&offset=0", KEY, None),
    ("providers past the end", "GET", pp + "${REGION}&offset=1", KEY, None),
    ("providers unknown region", "GET", pp + "reg_missing", KEY, None),
    ("providers empty region", "GET", pp, KEY, None),
    ("providers no region", "GET", "/store/payment-providers", KEY, None),
    ("providers order", "GET", pp + "${REGION}&order=id", KEY, None),
    ("providers star", "GET", pp + "${REGION}&fields=*", KEY, None),
])

# Adding a variant already in the cart (the merge of getLineItemActionsStep) and creating a cart
# with items (rust/app/src/store/cart_items.rs). Named zz-z so it records last (one reset for
# all): its writes on the fixture carts change nothing another file sees. The merges go to
# CART_EMPTY, which the files before leave with one gift wrap item (no metadata) and shorts items
# with and without metadata; the new carts are its own.
V["VARIANT_M"] = sql("select id from product_variant where sku = 'SHORTS-M'")
V["VARIANT_S"] = sql("select id from product_variant where sku = 'SHORTS-S'")
add = lambda variant, quantity: {"variant_id": "${" + variant + "}", "quantity": quantity}
items = lambda *pairs: [add(v, q) for v, q in pairs]
cart = lambda *pairs: {"region_id": "${REGION}", "items": items(*pairs)}
# The answers of the merges leave the items out (`fields=id,total`): CART_EMPTY's rows have been
# updated many times by then, and where Postgres puts an updated row (the order of a cart's items,
# which Medusa reads with no ORDER BY) depends on page pruning, which other connections to the
# server can delay. The scenario cart-merge checks the whole answer on fresh carts. Creating a
# cart with one variant twice (two items in one millisecond, whose second ULID differs between
# Medusa runs) is also left to that scenario.
merge = "/store/carts/${CART_EMPTY}/line-items?fields=id,total"
write("zz-cart-zmerge.jsonl", [
    ("merge unmanaged", "POST", merge, KEY, add("VARIANT_WRAP", 2)),
    ("merge with item subtotal", "POST", merge + ",item_subtotal", KEY, add("VARIANT_WRAP", 1)),
    ("merge beside item with metadata", "POST", merge, KEY, add("VARIANT", 1)),
    ("merge with metadata", "POST", merge, KEY, {"variant_id": "${VARIANT_WRAP}", "quantity": 1, "metadata": {"gift": True}}),
    ("merge past the stock", "POST", merge, KEY, add("VARIANT", 999997)),
    ("merge past a million", "POST", merge, KEY, add("VARIANT_WRAP", 1000000)),
    ("merge raw totals", "POST", "/store/carts/${CART_EMPTY}/line-items?fields=id,raw_total", KEY, add("VARIANT_WRAP", 1)),
    ("merge on completed cart", "POST", "/store/carts/${CART_DONE}/line-items?fields=id,total", KEY, add("VARIANT_WRAP", 1)),
    ("merge on cart with address", "POST", "/store/carts/${CART_READY}/line-items?fields=id,total", KEY, add("VARIANT_WRAP", 1)),
    ("read after merges", "GET", "/store/carts/${CART_EMPTY}?fields=id,total,item_subtotal", KEY, None),
    ("create with item", "POST", "/store/carts", KEY, cart(("VARIANT_S", 2))),
    ("create with two items", "POST", "/store/carts", KEY, cart(("VARIANT_S", 1), ("VARIANT_WRAP", 3))),
    ("create with items and fields", "POST", "/store/carts?fields=id,total,*items", KEY,
     cart(("VARIANT_WRAP", 1), ("VARIANT_M", 2))),
    ("create with no items", "POST", "/store/carts", KEY, {"region_id": "${REGION}", "items": []}),
    ("create with item metadata", "POST", "/store/carts", KEY,
     {"region_id": "${REGION}", "items": [{"variant_id": "${VARIANT_WRAP}", "quantity": 1, "metadata": {"a": 1}}]}),
    ("create past the stock", "POST", "/store/carts", KEY, cart(("VARIANT_M", 999998))),
    ("create with draft product", "POST", "/store/carts", KEY, cart(("VARIANT_DRAFT", 1))),
    ("create with missing variant", "POST", "/store/carts", KEY,
     {"region_id": "${REGION}", "items": [{"variant_id": "variant_missing", "quantity": 1}]}),
    ("create with zero", "POST", "/store/carts", KEY, cart(("VARIANT_WRAP", 0))),
    ("create with items and email", "POST", "/store/carts", KEY,
     {**cart(("VARIANT_WRAP", 1)), "email": "zz-merge@example.com"}),
])

# Addresses and tax lines (rust/app/src/store/cart_update.rs, cart_taxes.rs). Named to record after
# the files above (one reset for all): CART_EMPTY then holds one item, a guest customer with the
# cart's email and no address; CART_ITEMS a guest customer and no live item; CART_READY a German
# address and a shipping method. The fixture has tax regions without rates, so no tax line exists.
taxes = "/store/carts/${CART_READY}/taxes"
berlin = {"first_name": "Ana", "last_name": "Paz", "address_1": "Weg 3", "city": "Berlin", "country_code": "de",
          "postal_code": "10115", "phone": "+49 30 000000"}
paris = {"first_name": "Ana", "address_1": "Rue 1", "city": "Paris", "country_code": "fr", "postal_code": "75001"}
# CART_EMPTY has several items by now (zz-cart-zmerge): Medusa reads them with no ORDER BY, so
# their order is not stable between runs, and the cases on it leave the item list out.
write("zz-store-addresses-taxes.jsonl", [
    ("taxes", "POST", taxes, KEY, None),
    ("taxes with fields", "POST", taxes + "?fields=id,total,tax_total,*items", KEY, None),
    ("taxes empty body", "POST", taxes, KEY, {}),
    ("taxes body with fields", "POST", taxes, KEY, {"fields": "id"}),
    ("taxes body unknown key", "POST", taxes, KEY, {"foo": 1}),
    ("taxes raw totals", "POST", taxes + "?fields=id,raw_total", KEY, None),
    ("taxes logged in", "POST", taxes, AUTH, None),
    ("taxes no key", "POST", taxes, {}, None),
    ("taxes without address", "POST", "/store/carts/${CART_EMPTY}/taxes", KEY, None),
    ("taxes completed cart", "POST", "/store/carts/${CART_DONE}/taxes", KEY, None),
    ("taxes missing cart", "POST", "/store/carts/cart_missing/taxes", KEY, None),
    ("shipping address", "POST", "/store/carts/${CART_EMPTY}?fields=id,email,metadata,total,item_total,*shipping_address,*billing_address", KEY, {"shipping_address": berlin}),
    ("billing address", "POST", "/store/carts/${CART_EMPTY}?fields=id,*billing_address,*shipping_address", KEY,
     {"billing_address": {**berlin, "country_code": "DE", "company": "", "metadata": {"door": "2B", "n": 3}}}),
    ("taxes after address", "POST", "/store/carts/${CART_EMPTY}/taxes?fields=id,total,item_total", KEY, None),
    ("same address again", "POST", "/store/carts/${CART_EMPTY}?fields=id,email,metadata,total,item_total,*shipping_address,*billing_address", KEY, {"shipping_address": berlin}),
    ("both addresses", "POST", "/store/carts/${CART_ITEMS}?fields=id,email,*customer,*shipping_address", KEY,
     {"shipping_address": paris, "billing_address": paris}),
    ("address and metadata", "POST", "/store/carts/${CART_ITEMS}", KEY,
     {"shipping_address": {"city": "Lyon", "country_code": "fr"}, "metadata": {"step": "address"}}),
    ("address and email of a customer", "POST", "/store/carts/${CART_ITEMS}", KEY,
     {"email": "ana@example.com", "shipping_address": paris}),
    ("address on cart with shipping method", "POST", "/store/carts/${CART_READY}", KEY, {"shipping_address": paris}),
    ("address on completed cart", "POST", "/store/carts/${CART_DONE}", KEY, {"shipping_address": paris}),
    ("address upper case country", "POST", "/store/carts/${CART_EMPTY}", KEY, {"shipping_address": {"country_code": "DE"}}),
    ("address outside region", "POST", "/store/carts/${CART_EMPTY}", KEY, {"shipping_address": {"country_code": "us"}}),
    ("address with id", "POST", "/store/carts/${CART_EMPTY}", KEY, {"shipping_address": {"id": "caaddr_missing"}}),
    ("address null", "POST", "/store/carts/${CART_EMPTY}", KEY, {"shipping_address": None}),
    ("address unknown key", "POST", "/store/carts/${CART_EMPTY}?fields=id,email,metadata,total,item_total,*shipping_address,*billing_address", KEY, {"shipping_address": {"street": "Main 1"}}),
    ("address null in metadata array", "POST", "/store/carts/${CART_EMPTY}", KEY,
     {"billing_address": {"first_name": "Bo", "metadata": {"tags": ["a", None]}}}),
    ("address missing cart", "POST", "/store/carts/cart_missing", KEY, {"shipping_address": paris}),
    ("read after addresses", "GET", "/store/carts/${CART_EMPTY}?fields=id,email,metadata,total,item_total,*shipping_address,*billing_address", KEY, None),
])

# Choosing a shipping method (POST /store/carts/:id/shipping-methods). Named so it records after
# every other file (one reset for all), so none of their cases sees its writes. The carts are
# as the files before left them: CART_ITEMS has items
# and an email, CART_READY a German address and the fixture's Express method, CART_EMPTY items
# and a guest customer. Both options share the default shipping profile, so each choice replaces
# the cart's method.
V["SO_STANDARD"] = first("shipping_option", "name = 'Standard Shipping'")
V["SO_EXPRESS"] = first("shipping_option", "name = 'Express Shipping'")
sm = "/store/carts/${%s}/shipping-methods"
write("zz-store-shipping-methods.jsonl", [
    ("method on cart with items", "POST", sm % "CART_ITEMS", KEY, {"option_id": "${SO_STANDARD}"}),
    ("replace with fields", "POST", sm % "CART_ITEMS" + "?fields=id,total,shipping_total,*shipping_methods", KEY,
     {"option_id": "${SO_EXPRESS}"}),
    ("same option again", "POST", sm % "CART_ITEMS", KEY, {"option_id": "${SO_EXPRESS}"}),
    ("method on cart with address", "POST", sm % "CART_READY", KEY, {"option_id": "${SO_STANDARD}"}),
    ("method on cart with customer", "POST", sm % "CART_EMPTY" + "?fields=id,item_total,shipping_total,total", KEY,
     {"option_id": "${SO_EXPRESS}"}),
    ("method on completed cart", "POST", sm % "CART_DONE", KEY, {"option_id": "${SO_STANDARD}"}),
    ("method on missing cart", "POST", "/store/carts/cart_missing/shipping-methods", KEY,
     {"option_id": "${SO_STANDARD}"}),
    ("unknown option", "POST", sm % "CART_ITEMS", KEY, {"option_id": "so_missing"}),
    ("no option", "POST", sm % "CART_ITEMS", KEY, {}),
    ("options as array", "POST", sm % "CART_ITEMS", KEY, [{"option_id": "${SO_STANDARD}"}]),
    ("method with data", "POST", sm % "CART_ITEMS", KEY, {"option_id": "${SO_EXPRESS}", "data": {"door": "back"}}),
    ("method no key", "POST", sm % "CART_ITEMS", {}, {"option_id": "${SO_STANDARD}"}),
    ("method logged in", "POST", sm % "CART_READY", AUTH, {"option_id": "${SO_EXPRESS}"}),
    ("read after methods", "GET", "/store/carts/${CART_ITEMS}?fields=id,total,shipping_total,*shipping_methods",
     KEY, None),
])

# Payment collections and sessions with the system provider (rust/app/src/store/payment_collections.rs).
# CART_READY (address, shipping method, no collection in the fixture) gets its collection here,
# answered in Rust; the completed cart's collection is answered as it is. Sessions need a
# collection made during the run, whose id no input can name: they are checked by
# scenarios/cart-payment.json; here only the requests left to Medusa.
V["PAYCOL_DONE"] = sql(f"select payment_collection_id from cart_payment_collection where cart_id = '{V['CART_DONE']}'")
pc = "/store/payment-collections"
ps = pc + "/${PAYCOL_DONE}/payment-sessions"
system = {"provider_id": "pp_system_default"}
write("zzz-zpayment-collections.jsonl", [
    ("collection for cart ready", "POST", pc, KEY, {"cart_id": "${CART_READY}"}),
    ("collection again with fields", "POST", pc + "?fields=id,amount,status,*payment_sessions", KEY,
     {"cart_id": "${CART_READY}"}),
    ("collection of completed cart", "POST", pc, KEY, {"cart_id": "${CART_DONE}"}),
    ("collection of completed cart fields", "POST",
     pc + "?fields=id,status,payment_sessions.id,payment_sessions.status,payment_sessions.amount", KEY,
     {"cart_id": "${CART_DONE}"}),
    ("collection with providers", "POST", pc + "?fields=%2Bpayment_providers.id", KEY, {"cart_id": "${CART_DONE}"}),
    ("collection with raw fields", "POST", pc + "?fields=id,raw_amount", KEY, {"cart_id": "${CART_DONE}"}),
    ("collection missing cart", "POST", pc, KEY, {"cart_id": "cart_missing"}),
    ("collection extra field", "POST", pc, KEY, {"cart_id": "${CART_READY}", "metadata": {"a": "b"}}),
    ("collection no cart id", "POST", pc, KEY, {}),
    ("collection logged in", "POST", pc, AUTH, {"cart_id": "${CART_DONE}"}),
    ("collection no key", "POST", pc, {}, {"cart_id": "${CART_DONE}"}),
    ("collection unknown query", "POST", pc + "?limit=1", KEY, {"cart_id": "${CART_DONE}"}),
    ("session on authorized collection", "POST", ps, KEY, system),
    ("session other provider", "POST", ps, KEY, {"provider_id": "pp_stripe_stripe"}),
    ("session no provider", "POST", ps, KEY, {}),
    ("session extra field", "POST", ps, KEY, {**system, "context": {}}),
    ("session logged in", "POST", ps, AUTH, system),
    ("session missing collection", "POST", pc + "/pay_col_missing/payment-sessions", KEY, system),
])

# Customer account writes (rust/app/src/store/customer_writes.rs) on the fixture customer, as the
# files before leave it (writes.jsonl deleted its first address; its "Work" address is left).
# Named zzz- so it records after every zz- file: its writes change no case recorded before it.
# Creating a customer needs the registration token of an identity made during the run, which no
# input can name: scenarios/customer-writes.json covers it; here only the cases left to Medusa.
V["ADDRESS_WORK"] = sql(f"select id from customer_address where customer_id = '{V['CUSTOMER']}' "
                        "and address_name = 'Work'")


def actorless(auth_identity):
    return {**KEY, "authorization": "Bearer " + jwt({
        "actor_id": "", "actor_type": "customer", "auth_identity_id": auth_identity,
        "auth_provider": "emailpass", "mfa_enabled": False, "mfa_challenge_completed_at": None,
        "app_metadata": {}, "user_metadata": {}, "iat": 1796400000, "exp": 4102444800,
    })}


me, addresses = "/store/customers/me", "/store/customers/me/addresses"
write("zzz-customer-writes.jsonl", [
    ("update me", "POST", me, AUTH, {"first_name": "Ana Maria", "metadata": {"vip": True, "level": 2.0}}),
    ("update me fields", "POST", me + "?fields=id,last_name,metadata", AUTH,
     {"last_name": "Paz Soto", "company_name": "Paz SAC", "metadata": {"vip": "", "n": 1}}),
    ("update me null", "POST", me, AUTH, {"company_name": None}),
    ("update me unchanged", "POST", me, AUTH, {"last_name": "Paz Soto"}),
    ("update me metadata null", "POST", me + "?fields=id,metadata", AUTH, {"metadata": None}),
    ("update me email", "POST", me, AUTH, {"email": "other@example.com"}),
    ("update me no token", "POST", me, KEY, {"first_name": "X"}),
    ("update me orders", "POST", me + "?fields=id,*orders", AUTH, {"first_name": "Ana"}),
    ("update me query", "POST", me + "?expand=addresses", AUTH, {"first_name": "Ana"}),
    ("add address default billing", "POST", addresses, AUTH,
     {"address_name": "Casa", "address_1": "Av. Arequipa 1", "city": "Lima", "country_code": "pe",
      "is_default_billing": True, "metadata": {"floor": 3}}),
    ("add address default shipping", "POST", addresses + "?fields=id,*addresses", AUTH,
     {"address_1": "Jr. Lampa 2", "city": "Lima", "country_code": "PE", "province": None,
      "is_default_shipping": True}),
    ("add address unknown key", "POST", addresses, AUTH, {"city": "Lima", "customer_id": "${CUSTOMER}"}),
    ("update address default shipping", "POST", addresses + "/${ADDRESS_WORK}", AUTH,
     {"is_default_shipping": True, "phone": "+49 40 000000", "metadata": {"door": "B"}}),
    ("update address unchanged", "POST", addresses + "/${ADDRESS_WORK}", AUTH, {"city": "Hamburg"}),
    ("update address metadata empty", "POST", addresses + "/${ADDRESS_WORK}", AUTH, {"metadata": {}}),
    ("update address missing", "POST", addresses + "/cuaddr_missing", AUTH, {"city": "Lima"}),
    ("delete address missing", "DELETE", addresses + "/cuaddr_missing", AUTH, None),
    ("delete address", "DELETE", addresses + "/${ADDRESS_WORK}?fields=id,email,*addresses", AUTH, None),
    ("delete address again", "DELETE", addresses + "/${ADDRESS_WORK}", AUTH, None),
    ("create customer logged in", "POST", "/store/customers", AUTH, {"email": "ana@example.com"}),
    ("create customer identity with account", "POST", "/store/customers",
     actorless(sql(f"select id from auth_identity where app_metadata->>'customer_id' = '{V['CUSTOMER']}'")),
     {"email": "ana@example.com"}),
    ("create customer unknown identity", "POST", "/store/customers", actorless("authid_missing"),
     {"email": "zzz-1@example.com"}),
    ("create customer no token", "POST", "/store/customers", KEY, {"email": "zzz-2@example.com"}),
])

# The first Admin API reads (rust/app/src/admin/) and the admin user's login, with the fixture's
# admin user (`medusa user` in tools/make-fixture.sh) and its secret API key. Every path of
# scenarios/reads-admin.txt with the admin's bearer token, then the requests left to Medusa:
# no credential, other credentials (a customer token, the secret key as Basic or as Bearer, a
# token with MFA pending), CORS. Reads only: nothing a later file sees changes.
V["USER"] = first('"user"')
V["STORE"] = first("store")
V["SALES_CHANNEL"] = first("sales_channel")
V["STOCK_LOCATION"] = first("stock_location")
V["PUBLISHABLE_KEY"] = first("api_key", "type = 'publishable'")
V["SECRET_KEY"] = first("api_key", "type = 'secret'")
V["TAX_REGION"] = first("tax_region")
V["SHIPPING_PROFILE"] = first("shipping_profile")
admin_identity = sql(f"select id from auth_identity where app_metadata->>'user_id' = '{V['USER']}'")
admin_claims = {
    "actor_id": V["USER"], "actor_type": "user", "auth_identity_id": admin_identity, "auth_provider": "emailpass",
    "mfa_enabled": False, "mfa_challenge_completed_at": None, "app_metadata": {"user_id": V["USER"]},
    "user_metadata": {}, "iat": 1796400000, "exp": 4102444800,
}
ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
# The fixture's secret key (tools/fixture_steps.py prints it when it creates it); a local test key.
SECRET = "sk_ceb3f96e735f115391d0bba2aef32d87afadee6bf1aa44cd9cd6fe6a9a130188"
admin_login = {"email": "admin@example.com", "password": "admin password 1"}
admin_reads = []
for line in open(os.path.join(ROOT, "scenarios/reads-admin.txt")):
    line = line.strip()
    if line and not line.startswith("#"):
        admin_reads.append((line.replace("/admin/", "") + " " + line.split("?")[-1][:30], "GET", line, ADMIN, None))
write("zz-admin-basics.jsonl", [
    ("user login", "POST", "/auth/user/emailpass", {}, admin_login),
    ("user login wrong password", "POST", "/auth/user/emailpass", {}, {**admin_login, "password": "nope"}),
    ("user login unknown email", "POST", "/auth/user/emailpass", {}, {"email": "nobody@example.com", "password": "x"}),
    ("user login customer email", "POST", "/auth/user/emailpass", {},
     {"email": "ana@example.com", "password": "correct horse battery"}),
    ("user login extra field", "POST", "/auth/user/emailpass", {}, {**admin_login, "remember": True}),
    ("user login no password", "POST", "/auth/user/emailpass", {}, {"email": "admin@example.com"}),
    ("user login query", "POST", "/auth/user/emailpass?x=1", {}, admin_login),
    *admin_reads,
    ("me no token", "GET", "/admin/users/me", {}, None),
    ("users no token", "GET", "/admin/users", {}, None),
    ("users bad token", "GET", "/admin/users", {"authorization": "Bearer nope"}, None),
    ("users customer token", "GET", "/admin/users", {"authorization": f"Bearer {V['TOKEN']}"}, None),
    ("users mfa pending", "GET", "/admin/users",
     {"authorization": "Bearer " + jwt({**admin_claims, "mfa_enabled": True})}, None),
    ("users actorless token", "GET", "/admin/users",
     {"authorization": "Bearer " + jwt({**admin_claims, "actor_id": ""})}, None),
    ("me secret key basic", "GET", "/admin/users/me",
     {"authorization": "Basic " + base64.b64encode(f"{SECRET}:".encode()).decode()}, None),
    ("api keys secret key basic", "GET", "/admin/api-keys?fields=id,type,token",
     {"authorization": f"Basic {SECRET}"}, None),
    ("users secret key bearer", "GET", "/admin/users", {"authorization": f"Bearer {SECRET}"}, None),
    ("users origin", "GET", "/admin/users", {**ADMIN, "origin": "http://localhost:9000"}, None),
    ("me unknown user", "GET", "/admin/users/me",
     {"authorization": "Bearer " + jwt({**admin_claims, "actor_id": "user_missing"})}, None),
])

# Tax lines with rates (rust/app/src/taxes.rs, used by cart_update.rs, cart_taxes.rs and
# cart_shipping.rs). The fixture's rates are all in Italy (reference/src/scripts/seed-taxes.ts),
# where no other file ships, and the cart is its own (CART_TAX: one item, two T-shirts of type
# Clothing; no address), so these cases see nothing the files before them write; named zzzz- to
# record last, so no case of theirs sees these writes in its effects (a case's effects are
# everything written since the reset). Each request writes at most one tax line per table: rows
# created in one millisecond get ULIDs in no stable order. Several items and a combinable
# province (two lines per item) are checked by scenarios/cart-taxes.json.
V["CART_TAX"] = first("cart", "metadata->>'fixture' = 'taxes'")
ct = "/store/carts/${CART_TAX}"
rome = {"first_name": "Ana", "address_1": "Via Roma 1", "city": "Roma", "country_code": "it", "postal_code": "00184"}
lines = "?fields=id,total,tax_total,item_tax_total,shipping_tax_total,*items.tax_lines,*shipping_methods.tax_lines"
write("zzzz-store-taxes-rates.jsonl", [
    ("taxes without address", "POST", ct + "/taxes", KEY, None),
    ("address in italy", "POST", ct, KEY, {"shipping_address": rome}),
    ("read after italy", "GET", ct + lines, KEY, None),
    ("taxes again", "POST", ct + "/taxes", KEY, None),
    ("taxes with item totals", "POST", ct + "/taxes?fields=id,total,*items", KEY, None),
    ("metadata keeps tax lines", "POST", ct + lines, KEY, {"metadata": {"step": "taxes"}}),
    ("province without region", "POST", ct + lines, KEY,
     {"shipping_address": {**rome, "city": "Milano", "postal_code": "20121", "province": "IT-RM"}}),
    ("shipping method with taxes", "POST", ct + "/shipping-methods" + lines, KEY, {"option_id": "${SO_STANDARD}"}),
    ("replace taxed shipping method", "POST", ct + "/shipping-methods", KEY, {"option_id": "${SO_EXPRESS}"}),
    ("taxes with shipping method", "POST", ct + "/taxes" + lines, KEY, None),
    ("taxes logged in", "POST", ct + "/taxes", AUTH, None),
    ("read after taxes", "GET", ct, KEY, None),
    ("address on taxed cart with method", "POST", ct + lines, KEY, {"shipping_address": rome}),
])

# The payment collection's refresh (rust/app/src/store/payment_refresh.rs), which the line item,
# cart update and shipping method routes run last. Named zzzz- so it records after every other
# file (one reset for all): CART_READY then has its collection (zzz-zpayment-collections, no
# session) and the Standard method; CART_ITEMS an address, the Express method and no collection,
# which it gets here. Every fixture cart has an address and a method by now, so the line item and
# cart update routes go to Medusa here; scenarios/cart-payment-refresh.json checks them answered
# in Rust, with sessions (a collection made during the run, whose id no input can name).
write("zzzz-payment-refresh.jsonl", [
    ("collection for cart items", "POST", pc + "?fields=id,amount,currency_code,status", KEY,
     {"cart_id": "${CART_ITEMS}"}),
    ("method changes the amount", "POST",
     sm % "CART_ITEMS" + "?fields=id,total,shipping_total,*payment_collection", KEY,
     {"option_id": "${SO_STANDARD}"}),
    ("collection after method", "POST", pc + "?fields=id,amount,raw_amount", KEY,
     {"cart_id": "${CART_ITEMS}"}),
    ("same method keeps the amount", "POST", sm % "CART_ITEMS" + "?fields=id,total,*payment_collection", KEY,
     {"option_id": "${SO_STANDARD}"}),
    ("method on cart ready with collection", "POST", sm % "CART_READY", KEY, {"option_id": "${SO_EXPRESS}"}),
    ("collection of cart ready after method", "POST", pc + "?fields=id,amount,*payment_sessions", KEY,
     {"cart_id": "${CART_READY}"}),
    ("method with data and collection", "POST", sm % "CART_ITEMS", KEY,
     {"option_id": "${SO_EXPRESS}", "data": {"door": "back"}}),
    ("add item with collection and address", "POST", "/store/carts/${CART_ITEMS}/line-items", KEY,
     {"variant_id": "${VARIANT_WRAP}", "quantity": 1}),
    ("update cart with collection and method", "POST", "/store/carts/${CART_ITEMS}", KEY,
     {"metadata": {"step": "payment"}}),
    ("read cart with collection", "GET",
     "/store/carts/${CART_ITEMS}?fields=id,total,*payment_collection,*payment_collection.payment_sessions",
     KEY, None),
])

# The cart of a logged-in customer (rust/app/src/store/cart_actor.rs). Its writes are new carts
# only, so no other file sees them; the fixture carts are only read, or "transferred" to the
# customer they already have, which writes nothing. A token is minted for the fixture's guest
# customers too: Medusa's authenticate middleware does not look the actor up. Transfers that
# write, and line items, cart updates and shipping methods with a token, are chained in
# scenarios/customer-cart.json.
V["CUSTOMER_READY"] = sql(f"select customer_id from cart where id = '{V['CART_READY']}'")
V["CUSTOMER_DONE"] = sql(f"select customer_id from cart where id = '{V['CART_DONE']}'")


def bearer(actor_id):
    return {**KEY, "authorization": "Bearer " + jwt({
        "actor_id": actor_id, "actor_type": "customer", "auth_identity_id": "authid_none",
        "auth_provider": "emailpass", "mfa_enabled": False, "mfa_challenge_completed_at": None,
        "app_metadata": {"customer_id": actor_id}, "user_metadata": {}, "iat": 1796400000,
        "exp": 4102444800,
    })}


READY, DONE, MISSING = bearer(V["CUSTOMER_READY"]), bearer(V["CUSTOMER_DONE"]), bearer("cus_missing")
region = {"region_id": "${REGION}"}
owner = "?fields=id,email,customer_id"
write("zz-customer-carts.jsonl", [
    ("create logged in", "POST", "/store/carts", AUTH, region),
    ("create logged in with items", "POST", "/store/carts", AUTH, cart(("VARIANT_WRAP", 1))),
    ("create logged in fields", "POST", "/store/carts?fields=id,email,customer_id,*customer", AUTH, region),
    ("create guest token", "POST", "/store/carts" + owner, READY, region),
    ("create logged in with email", "POST", "/store/carts", AUTH, {**region, "email": "zz-cc@example.com"}),
    ("create missing customer", "POST", "/store/carts", MISSING, region),
    ("create bad token", "POST", "/store/carts" + owner, {**KEY, "authorization": "Bearer nope"}, region),
    ("read with token", "GET", "/store/carts/${CART_READY}" + owner, AUTH, None),
    ("read customer with token", "GET", "/store/carts/${CART_READY}?fields=id,*customer", READY, None),
    ("transfer same customer", "POST", "/store/carts/${CART_READY}/customer" + owner, READY, {}),
    ("transfer same customer no body", "POST", "/store/carts/${CART_READY}/customer" + owner, READY, None),
    ("transfer completed same customer", "POST", "/store/carts/${CART_DONE}/customer" + owner, DONE, {}),
    ("transfer no token", "POST", "/store/carts/${CART_READY}/customer", KEY, {}),
    ("transfer additional data", "POST", "/store/carts/${CART_READY}/customer", READY,
     {"additional_data": {"a": 1}}),
    ("transfer missing cart", "POST", "/store/carts/cart_missing/customer", AUTH, {}),
    ("transfer missing customer", "POST", "/store/carts/${CART_READY}/customer", MISSING, {}),
    ("transfer raw totals", "POST", "/store/carts/${CART_READY}/customer?fields=id,raw_total", READY, {}),
])

# The rest of customer auth (rust/app/src/auth_reset.rs, auth_session.rs): password reset and
# update, and sessions. Its own emails. A reset token travels only in its event, so the update
# with a live token is left to scenarios/auth-sessions.json; here the tokens are forged with the
# reference's JWT secret and match no stored reset token. Named zz-auth2 to record right after
# zz-auth (one reset for all); nothing in it depends on what the files before leave.
reset, update = "/auth/customer/emailpass/reset-password", "/auth/customer/emailpass/update"


def bearer(claims):
    return {**KEY, "authorization": "Bearer " + jwt(claims)}


def reset_token(**claims):
    return bearer({"entity_id": "zz-auth2-1@example.com", "provider": "emailpass", "actor_type": "customer",
                   "purpose": "reset", "iat": 1796400000, "exp": 4102444800,
                   "jti": "00000000-0000-4000-8000-000000000000", **claims})


unregistered = bearer({
    "actor_id": "", "actor_type": "customer", "auth_identity_id": "authid_zzauth2", "auth_provider": "emailpass",
    "mfa_enabled": False, "mfa_challenge_completed_at": None, "app_metadata": {}, "user_metadata": {},
    "iat": 1796400000, "exp": 4102444800,
})
expired = bearer({"actor_id": V["CUSTOMER"], "actor_type": "customer", "auth_identity_id": identity,
                  "iat": 1700000000, "exp": 1700000001})
mfa = bearer({"actor_id": V["CUSTOMER"], "actor_type": "customer", "auth_identity_id": identity,
              "auth_provider": "emailpass", "mfa_enabled": True, "mfa_challenge_completed_at": None,
              "iat": 1796400000, "exp": 4102444800})
new_password = {"password": "thirteen grey owls"}
write("zz-auth2.jsonl", [
    ("register", "POST", "/auth/customer/emailpass/register", KEY, creds("zz-auth2-1@example.com", "twelve grey owls")),
    ("reset", "POST", reset, KEY, {"identifier": "zz-auth2-1@example.com"}),
    ("reset again with metadata", "POST", reset, KEY,
     {"identifier": "zz-auth2-1@example.com", "metadata": {"url": "https://shop.example.com", "n": 1.0}}),
    ("reset unknown email", "POST", reset, KEY, {"identifier": "zz-auth2-0@example.com"}),
    ("reset empty identifier", "POST", reset, KEY, {"identifier": ""}),
    ("reset no identifier", "POST", reset, KEY, {"email": "zz-auth2-1@example.com"}),
    ("reset unknown key", "POST", reset, KEY, {"identifier": "zz-auth2-1@example.com", "x": 1}),
    ("reset metadata null", "POST", reset, KEY, {"identifier": "zz-auth2-1@example.com", "metadata": None}),
    ("reset with query", "POST", reset + "?x=1", KEY, {"identifier": "zz-auth2-1@example.com"}),
    ("reset user actor", "POST", "/auth/user/emailpass/reset-password", KEY, {"identifier": "zz-auth2-1@example.com"}),
    ("update no token", "POST", update, KEY, new_password),
    ("update login token", "POST", update, AUTH, new_password),
    ("update unknown reset token", "POST", update, reset_token(), new_password),
    ("update reset token of another actor", "POST", update, reset_token(actor_type="user"), new_password),
    ("update token without purpose", "POST", update, reset_token(purpose="login"), new_password),
    ("update token without jti", "POST", update, reset_token(jti=""), new_password),
    ("update empty password", "POST", update, reset_token(), {"password": ""}),
    ("update expired token", "POST", update, expired, new_password),
    ("session", "POST", "/auth/session", AUTH, None),
    ("session unregistered", "POST", "/auth/session", unregistered, None),
    ("session mfa enabled", "POST", "/auth/session", mfa, None),
    ("session expired token", "POST", "/auth/session", expired, None),
    ("session no token", "POST", "/auth/session", KEY, None),
    ("session with cookie", "POST", "/auth/session", {**AUTH, "cookie": "connect.sid=s%3Anone.x"}, None),
    ("session json body", "POST", "/auth/session", AUTH, {}),
    ("session delete bad cookie", "DELETE", "/auth/session", {**KEY, "cookie": "connect.sid=s%3Anone.x"}, None),
    ("session delete unknown session", "DELETE", "/auth/session",
     # "none" signed with the reference's cookie secret: a valid cookie for a session never stored.
     {**KEY, "cookie": "connect.sid=s%3Anone.iiojQbm9pSVKqVewN4EGsJalZUtnT1pkAwhAQf7f7R4"}, None),
    ("session get", "GET", "/auth/session", KEY, None),
])

# Completing a cart and reading the order (rust/app/src/store/cart_complete.rs, orders.rs). Named
# zzzzz- so it records after every other file. A cart that completes needs a payment session made
# during the run, whose collection id no input can name: scenarios/checkout.json covers the order
# created in Rust. Here: the fixture's order read (its own columns and summary in Rust, totals and
# items left to Medusa), the completed cart completed again (the workflow's second run answers its
# order), and the carts the workflow refuses, as the files before leave them (CART_READY has a
# collection without a session, CART_ITEMS no shipping method). The last case is the refused
# completion of CART_READY.
order = "/store/orders/${ORDER}"
done = "/store/carts/${CART_DONE}/complete"
write("zzzzz-complete.jsonl", [
    ("order columns", "GET", order + "?fields=id,email,display_id,status,currency_code,metadata,created_at", KEY,
     None),
    ("order summary and statuses", "GET",
     order + "?fields=summary,payment_status,fulfillment_status,customer_id,sales_channel_id,region_id", KEY, None),
    ("order version dropped", "GET", order + "?fields=version,custom_display_id,updated_at", KEY, None),
    ("order default fields", "GET", order, KEY, None),
    ("order total", "GET", order + "?fields=id,total", KEY, None),
    ("order plus email", "GET", order + "?fields=%2Bemail", KEY, None),
    ("order items", "GET", order + "?fields=id,*items", KEY, None),
    ("order payment collections", "GET", order + "?fields=id,payment_collections.id", KEY, None),
    ("order missing", "GET", "/store/orders/order_missing?fields=id", KEY, None),
    ("order unknown query", "GET", order + "?fields=id&limit=1", KEY, None),
    ("order logged in", "GET", order + "?fields=id", AUTH, None),
    ("order no key", "GET", order + "?fields=id", {}, None),
    ("complete done cart columns", "POST", done + "?fields=id,display_id,email,summary,payment_status", KEY, None),
    ("complete done cart id", "POST", done + "?fields=id", KEY, None),
    ("complete done cart default", "POST", done, KEY, None),
    ("complete done cart total", "POST", done + "?fields=id,total", KEY, None),
    ("complete done cart logged in", "POST", done + "?fields=id", AUTH, None),
    ("complete done cart body", "POST", done + "?fields=id", KEY, {"idempotency_key": "x"}),
    ("complete missing cart", "POST", "/store/carts/cart_missing/complete", KEY, None),
    ("complete cart without method", "POST", "/store/carts/${CART_ITEMS}/complete", KEY, None),
    ("complete cart without session", "POST", "/store/carts/${CART_READY}/complete", KEY, None),
])

# zz-admin-catalog.jsonl: Admin API reads of the catalog (rust/app/src/admin_catalog/), every
# path of scenarios/reads-admin-catalog.txt with a user's bearer token, then the requests left to
# Medusa for their credentials. The fixture has no user: Medusa's `authenticate` only verifies
# the token (a read does not look the user up), so the token names a user id of its own. Reads
# only: it records before other zz- files, and a write here would show in their effects. The
# fixture has no price list; lists with rules were compared on a lab copy
# (rust/research/admin-catalog.md).
V.update({
    "COLLECTION": first("product_collection"),
    "CATEGORY": sql("select id from product_category where deleted_at is null and parent_category_id is null "
                    "and exists (select 1 from product_category c where c.parent_category_id = product_category.id) "
                    "order by id limit 1"),
    "INVENTORY": sql("select inventory_item_id from inventory_level where deleted_at is null "
                     "order by inventory_item_id limit 1"),
    "INVENTORY_EMPTY": sql("select id from inventory_item i where deleted_at is null and not exists "
                           "(select 1 from inventory_level l where l.inventory_item_id = i.id) order by id limit 1"),
    "PRODUCT_DRAFT": V["DRAFT"],
})
ADMIN = {"authorization": "Bearer " + jwt({
    "actor_id": "user_01ADMINCATALOG", "actor_type": "user", "auth_identity_id": "authid_01ADMINCATALOG",
    "auth_provider": "emailpass", "app_metadata": {"user_id": "user_01ADMINCATALOG"}, "user_metadata": {},
    "iat": 1796400000, "exp": 4102444800,
})}
admin_reads = []
for line in open(os.path.join(ROOT, "scenarios/reads-admin-catalog.txt")):
    line = line.strip()
    if line and not line.startswith("#"):
        admin_reads.append((line.split("?")[0].replace("/admin/", "") + " " + line.split("?")[-1][:30], "GET",
                            line, ADMIN, None))
write("zz-admin-catalog.jsonl", admin_reads + [
    ("tags no token", "GET", "/admin/product-tags", {}, None),
    ("tags customer token", "GET", "/admin/product-tags", AUTH, None),
    ("tags bad token", "GET", "/admin/product-tags", {"authorization": "Bearer nope"}, None),
    ("tags basic auth", "GET", "/admin/product-tags", {"authorization": "Basic c2tfbm9wZTo="}, None),
    ("products cookie", "GET", "/admin/products?fields=id", {**ADMIN, "cookie": "connect.sid=nope"}, None),
])

# Admin API reads of customers and marketing (rust/app/src/admin_customers/): every path of
# scenarios/reads-admin-customers.txt with an admin bearer token, then the credentials Rust must
# leave to Medusa. Named zz-admin- so it records right after writes.jsonl; it only reads. The
# fixture has no admin user: Medusa's `authenticate` does not look the user up, so a token signed
# with the reference secret for a user id is what Medusa would accept (the first user of the
# fixture when one is added). Groups, promotions, campaigns, return reasons and notifications are
# not in the fixture: their ids are ones that do not exist (the richer data was compared on a
# copy, see rust/research/admin-customers.md).
ADMIN_USER = first('"user"') or "user_01ADMINFIXTURE0000000000"
ADMIN = {"authorization": "Bearer " + jwt({
    "actor_id": ADMIN_USER, "actor_type": "user", "auth_identity_id": "authid_01ADMINFIXTURE00000000",
    "auth_provider": "emailpass", "mfa_enabled": False, "mfa_challenge_completed_at": None,
    "app_metadata": {"user_id": ADMIN_USER}, "user_metadata": {}, "iat": 1796400000, "exp": 4102444800,
})}
V.update({
    "OTHER": first("customer", "not has_account"),
    "GROUP": first("customer_group") or "cusgroup_01NOTINFIXTURE",
    "PROMOTION": first("promotion") or "promo_01NOTINFIXTURE",
    "PROMOTION_CODE": sql("select code from promotion where deleted_at is null order by id limit 1") or "NOTINFIXTURE",
    "BUYGET": first("promotion", "type = 'buyget'") or "promo_01NOTINFIXTURE2",
    "CAMPAIGN": first("promotion_campaign") or "procamp_01NOTINFIXTURE",
    "RETURN_REASON_CHILD": first("return_reason", "parent_return_reason_id is not null") or "rr_01NOTINFIXTURE2",
    "REFUND_REASON": first("refund_reason"),
    "NOTIFICATION": first("notification", "channel <> 'feed'") or "noti_01NOTINFIXTURE",
    "NOTIFICATION_FEED_OTHER": first("notification", "channel = 'feed'") or "noti_01NOTINFIXTURE2",
    "SHIPPING_OPTION": first("shipping_option"),
})
admin_reads = []
for line in open(os.path.join(ROOT, "scenarios/reads-admin-customers.txt")):
    line = line.strip()
    if line and not line.startswith("#"):
        admin_reads.append((line.split("?")[0].replace("/admin/", "") + " " + line.split("?")[-1][:30], "GET", line,
                            ADMIN, None))
customer_token = {"authorization": AUTH["authorization"]}
write("zz-admin-customers.jsonl", admin_reads + [
    # writes.jsonl deleted ${ADDRESS}; the "Work" address is still there when this file records.
    ("address work", "GET", "/admin/customers/${CUSTOMER}/addresses/${ADDRESS_WORK}", ADMIN, None),
    ("address work fields", "GET", "/admin/customers/${CUSTOMER}/addresses/${ADDRESS_WORK}?fields=*", ADMIN, None),
    ("customers no token", "GET", "/admin/customers", {}, None),
    ("customers customer token", "GET", "/admin/customers", customer_token, None),
    ("customers bad token", "GET", "/admin/customers", {"authorization": "Bearer nope"}, None),
    ("customers cookie", "GET", "/admin/customers", {**ADMIN, "cookie": "connect.sid=s%3Anone.x"}, None),
    ("customers basic", "GET", "/admin/customers", {"authorization": "Basic c2tfbm9wZTo="}, None),
    ("customers secret as bearer", "GET", "/admin/customers", {"authorization": "Bearer sk_nope"}, None),
    ("customers publishable key", "GET", "/admin/customers", {**ADMIN, **KEY}, None),
    ("customer no token", "GET", "/admin/customers/${CUSTOMER}", {}, None),
    ("addresses no token", "GET", "/admin/customers/${CUSTOMER}/addresses", {}, None),
    ("promotions no token", "GET", "/admin/promotions", {}, None),
    ("refund reason no token", "GET", "/admin/refund-reasons/${REFUND_REASON}", {}, None),
    ("notifications no token", "GET", "/admin/notifications", {}, None),
    ("shipping options no token", "GET", "/admin/shipping-options/${SHIPPING_OPTION}", {}, None),
    ("payment providers customer token", "GET", "/admin/payments/payment-providers", customer_token, None),
])

# Cart promotions (rust/app/src/store/cart_promotions.rs), with the fixture's promotions
# (reference/src/scripts/seed-promotions.ts) on CART_PROMO, the fixture's cart with one item (four
# Kraft gift wraps) that no other file touches. Named zzzz- to record last, so no other case sees
# its writes. One item, because two adjustments made in one request (one millisecond) get ULIDs
# whose order differs between runs, and each case's rows are compared in order: several codes at
# once, and carts with several items, are checked by scenarios/cart-promotions.json.
V["CART_PROMO"] = first("cart", "metadata->>'fixture' = 'promotions'")
promo = "/store/carts/${CART_PROMO}/promotions"
pf = promo + ("?fields=id,total,subtotal,discount_total,discount_subtotal,item_total,item_discount_total,"
              "promotions.id,promotions.code,promotions.is_automatic,promotions.application_method.value,"
              "promotions.application_method.type")
codes = lambda *c: {"promo_codes": list(c)}
write("zzzz-store-promotions.jsonl", [
    ("add unknown code", "POST", promo, KEY, codes("NOPE")),
    ("add code in lower case", "POST", promo, KEY, codes("pct10")),
    ("add percentage across", "POST", pf, KEY, codes("PCT10")),
    ("add the same code again", "POST", pf, KEY, codes("PCT10")),
    ("remove it", "DELETE", pf, KEY, codes("PCT10")),
    ("remove when none", "DELETE", pf, KEY, codes("PCT10")),
    ("add fixed each", "POST", pf, KEY, codes("FIX5EACH")),
    ("replace with nothing", "POST", pf, KEY, codes()),
    ("add fixed across order", "POST", pf + ",*items", KEY, codes("ORDER15")),
    ("remove fixed across order", "DELETE", pf, KEY, codes("ORDER15")),
    ("add again after removing", "POST", promo, KEY, codes("PCT10")),
    ("add draft code beside it", "POST", pf, KEY, codes("DRAFT20")),
    ("add shipping code beside it", "POST", pf, KEY, codes("SHIPFREE")),
    ("remove unknown code", "DELETE", pf, KEY, codes("NOPE")),
    ("remove with raw totals", "DELETE", promo + "?fields=id,raw_total", KEY, codes("PCT10")),
    ("add logged in", "POST", promo, AUTH, codes("PCT10")),
    ("remove short fields", "DELETE", promo + "?fields=id,promotions.code,total", KEY, codes("PCT10")),
    ("add short fields", "POST", promo + "?fields=id,promotions.code,total", KEY, codes("FIX5EACH")),
    ("add empty body", "POST", promo, KEY, {}),
    ("add codes not a list", "POST", promo, KEY, {"promo_codes": "PCT10"}),
    ("add unknown key", "POST", promo, KEY, {"promo_codes": ["PCT10"], "foo": 1}),
    ("add no key", "POST", promo, {}, codes("PCT10")),
    ("remove no body", "DELETE", promo, KEY, None),
    ("add on completed cart", "POST", "/store/carts/${CART_DONE}/promotions", KEY, codes("PCT10")),
    ("add on missing cart", "POST", "/store/carts/cart_missing/promotions", KEY, codes("PCT10")),
    ("remove on missing cart", "DELETE", "/store/carts/cart_missing/promotions", KEY, codes("PCT10")),
    ("read after promotions", "GET", "/store/carts/${CART_PROMO}", KEY, None),
])

# Admin taxes and price preferences (rust/app/src/admin/taxes.rs): the reads of tax rates, tax
# providers and price preferences, tax regions with provinces (the generic reader's identity map),
# and the writes. Named zzzzzz- to record after every other file (one reset for all): its writes
# change no case recorded before it, and it leaves Italy's regions and rates (zzzz-store-taxes-rates,
# the tax scenarios) alone: rates are created in other countries, and the one region deleted is
# Sweden's. Each request creates at most one row per table (rows made in one millisecond get ULIDs
# in no stable order). Rows created here have ids no input can name: updating, deleting and the
# rules of a rate made during the run are checked by scenarios/admin-taxes.json.
V.update({
    "TAX_REGION_IT": sql("select id from tax_region where country_code = 'it' and province_code is null"),
    "TAX_REGION_MI": sql("select id from tax_region where province_code = 'it-mi'"),
    "TAX_REGION_DE": sql("select id from tax_region where country_code = 'de' and province_code is null"),
    "TAX_REGION_SE": sql("select id from tax_region where country_code = 'se' and province_code is null"),
    "TAX_RATE_RULED": sql("select id from tax_rate where code = 'IT-RED'"),
    "TAX_RATE_MI": sql("select id from tax_rate where code = 'IT-MI'"),
    "PRICE_PREF": first("price_preference", "attribute = 'currency_code'"),
    "PRICE_PREF_REGION": first("price_preference", "attribute = 'region_id'"),
})
write("zzzzzz-admin-taxes.jsonl", [
    ("tax rates", "GET", "/admin/tax-rates", ADMIN, None),
    ("tax rates page", "GET", "/admin/tax-rates?limit=1&offset=1", ADMIN, None),
    ("tax rates region star", "GET", "/admin/tax-rates?fields=id,code,*tax_region", ADMIN, None),
    ("tax rates region field", "GET", "/admin/tax-rates?fields=id,tax_region.country_code", ADMIN, None),
    ("tax rates star rules", "GET", "/admin/tax-rates?fields=*,*rules", ADMIN, None),
    ("tax rates order code", "GET", "/admin/tax-rates?order=code", ADMIN, None),
    ("tax rates order rate", "GET", "/admin/tax-rates?order=-rate", ADMIN, None),
    ("tax rates filter region", "GET", "/admin/tax-rates?tax_region_id=${TAX_REGION_IT}", ADMIN, None),
    ("tax rates q", "GET", "/admin/tax-rates?q=IVA", ADMIN, None),
    ("tax rate with rule", "GET", "/admin/tax-rates/${TAX_RATE_RULED}", ADMIN, None),
    ("tax rate province", "GET", "/admin/tax-rates/${TAX_RATE_MI}", ADMIN, None),
    ("tax rate province parent", "GET",
     "/admin/tax-rates/${TAX_RATE_MI}?fields=id,*tax_region,*tax_region.parent", ADMIN, None),
    ("tax rate missing", "GET", "/admin/tax-rates/txr_missing", ADMIN, None),
    ("tax rates no token", "GET", "/admin/tax-rates", {}, None),
    ("tax rates customer token", "GET", "/admin/tax-rates", {"authorization": AUTH["authorization"]}, None),
    ("tax providers", "GET", "/admin/tax-providers", ADMIN, None),
    ("tax providers fields", "GET", "/admin/tax-providers?fields=id,*regions", ADMIN, None),
    ("tax providers page", "GET", "/admin/tax-providers?limit=1&offset=1", ADMIN, None),
    ("tax providers enabled", "GET", "/admin/tax-providers?is_enabled=true", ADMIN, None),
    ("price preferences", "GET", "/admin/price-preferences", ADMIN, None),
    ("price preferences page", "GET", "/admin/price-preferences?limit=1", ADMIN, None),
    ("price preferences fields", "GET", "/admin/price-preferences?fields=id,value", ADMIN, None),
    ("price preferences filter", "GET", "/admin/price-preferences?attribute=currency_code", ADMIN, None),
    ("price preference", "GET", "/admin/price-preferences/${PRICE_PREF}", ADMIN, None),
    ("price preference missing", "GET", "/admin/price-preferences/prpref_missing", ADMIN, None),
    ("tax region province", "GET", "/admin/tax-regions/${TAX_REGION_MI}", ADMIN, None),
    ("tax region with province", "GET", "/admin/tax-regions/${TAX_REGION_IT}", ADMIN, None),
    ("tax regions parent and rates", "GET", "/admin/tax-regions?fields=id,*parent,*tax_rates", ADMIN, None),
    ("tax regions star and rates", "GET", "/admin/tax-regions?fields=*,*tax_rates", ADMIN, None),
    ("tax regions parent fields", "GET", "/admin/tax-regions?fields=id,parent.country_code,*tax_rates", ADMIN, None),
    # Writes.
    ("create rate default", "POST", "/admin/tax-rates", ADMIN,
     {"tax_region_id": "${TAX_REGION}", "code": "GB-VAT", "name": "VAT", "rate": 20, "is_default": True}),
    ("create rate second default", "POST", "/admin/tax-rates", ADMIN,
     {"tax_region_id": "${TAX_REGION}", "code": "GB-VAT2", "name": "VAT 2", "rate": 21, "is_default": True}),
    ("create rate with rule", "POST", "/admin/tax-rates?fields=id,code,rate,*rules", ADMIN,
     {"tax_region_id": "${TAX_REGION_DE}", "code": "DE-RED", "name": "Reduced", "rate": 7.5,
      "is_combinable": True, "metadata": {"k": "v"},
      "rules": [{"reference": "product_type", "reference_id": "${TYPE}"}]}),
    ("create rate no name", "POST", "/admin/tax-rates", ADMIN, {"tax_region_id": "${TAX_REGION}", "code": "X"}),
    ("create rate unknown key", "POST", "/admin/tax-rates", ADMIN,
     {"tax_region_id": "${TAX_REGION}", "code": "X", "name": "X", "foo": 1}),
    ("create rate missing region", "POST", "/admin/tax-rates", ADMIN,
     {"tax_region_id": "txreg_missing", "code": "X", "name": "X"}),
    ("create rate no token", "POST", "/admin/tax-rates", {},
     {"tax_region_id": "${TAX_REGION}", "code": "X", "name": "X"}),
    ("update rate missing", "POST", "/admin/tax-rates/txr_missing", ADMIN, {"name": "X"}),
    ("delete rate missing", "DELETE", "/admin/tax-rates/txr_missing", ADMIN, None),
    ("add rule rate missing", "POST", "/admin/tax-rates/txr_missing/rules", ADMIN,
     {"reference": "product", "reference_id": "prod_x"}),
    ("delete rule missing", "DELETE", "/admin/tax-rates/txr_missing/rules/txrule_missing", ADMIN, None),
    ("create region with default rate", "POST", "/admin/tax-regions", ADMIN,
     {"country_code": "PT", "provider_id": "tp_system",
      "default_tax_rate": {"code": "PT-VAT", "name": "IVA", "rate": 23}}),
    ("create region again", "POST", "/admin/tax-regions", ADMIN, {"country_code": "pt", "provider_id": "tp_system"}),
    ("create province", "POST", "/admin/tax-regions?fields=id,country_code,province_code,parent_id,*parent", ADMIN,
     {"country_code": "gb", "province_code": "GB-SCT", "parent_id": "${TAX_REGION}", "metadata": {"n": 1}}),
    ("create region no provider", "POST", "/admin/tax-regions", ADMIN, {"country_code": "nl"}),
    ("delete region", "DELETE", "/admin/tax-regions/${TAX_REGION_SE}", ADMIN, None),
    ("delete region missing", "DELETE", "/admin/tax-regions/txreg_missing", ADMIN, None),
    ("create price preference", "POST", "/admin/price-preferences", ADMIN,
     {"attribute": "currency_code", "value": "usd", "is_tax_inclusive": True}),
    ("create price preference again", "POST", "/admin/price-preferences", ADMIN,
     {"attribute": "currency_code", "value": "usd"}),
    ("update price preference", "POST", "/admin/price-preferences/${PRICE_PREF_REGION}?fields=id,is_tax_inclusive",
     ADMIN, {"is_tax_inclusive": True}),
    ("update price preference missing", "POST", "/admin/price-preferences/prpref_missing", ADMIN,
     {"is_tax_inclusive": True}),
    ("delete price preference missing", "DELETE", "/admin/price-preferences/prpref_missing", ADMIN, None),
    ("tax rates after", "GET", "/admin/tax-rates?fields=id,code,is_default,tax_region_id,*rules", ADMIN, None),
    ("tax regions after", "GET", "/admin/tax-regions?limit=50", ADMIN, None),
    ("price preferences after", "GET", "/admin/price-preferences", ADMIN, None),
])

# Admin writes of the catalog (rust/app/src/admin_catalog/catalog_writes.rs, product_writes.rs),
# with the fixture admin's token. Named zzzzzz- to record after every other file (one reset for
# all), so no other case sees these writes. Only new rows: tags, types, collections and products of
# their own; the fixture's are not touched. A created row's id is one no input can name, so the
# updates and deletes answered in Rust are chained in scenarios/admin-products.json; here they go
# to ids that do not exist (Medusa's 404s, and its 200 for a delete). Each product has one option
# with one value and one variant with one price: rows of one table made in one request (one
# millisecond) get ULIDs in no stable order, and each case's rows are compared in order.
ADMIN_W = {"authorization": "Bearer " + jwt(admin_claims)}
CATALOG_SC, CATALOG_SP = V["SALES_CHANNEL"], V["SHIPPING_PROFILE"]


def simple_product(title, **extra):
    return {"title": title, "options": [{"title": "Size", "values": ["One"]}],
            "variants": [{"title": "One", "options": {"Size": "One"},
                          "prices": [{"currency_code": "eur", "amount": 15}]}], **extra}


write("zzzzzz-admin-products.jsonl", [
    ("tag create", "POST", "/admin/product-tags", ADMIN_W, {"value": "case-tag"}),
    ("tag create fields", "POST", "/admin/product-tags?fields=id,value,external_id", ADMIN_W,
     {"value": "case-tag-2", "external_id": "ext-2"}),
    ("tag create value taken", "POST", "/admin/product-tags", ADMIN_W, {"value": "case-tag"}),
    ("tag create metadata", "POST", "/admin/product-tags", ADMIN_W, {"value": "case-tag-3", "metadata": {"a": 1}}),
    ("tag create no value", "POST", "/admin/product-tags", ADMIN_W, {}),
    ("tag create relation fields", "POST", "/admin/product-tags?fields=*products", ADMIN_W, {"value": "case-tag-4"}),
    ("tag create no token", "POST", "/admin/product-tags", {}, {"value": "case-tag-5"}),
    ("tag create customer token", "POST", "/admin/product-tags", {"authorization": AUTH["authorization"]},
     {"value": "case-tag-6"}),
    ("tag create cookie", "POST", "/admin/product-tags", {**ADMIN_W, "cookie": "connect.sid=s%3Anone.x"},
     {"value": "case-tag-7"}),
    ("tag update missing", "POST", "/admin/product-tags/ptag_missing", ADMIN_W, {"value": "x"}),
    ("tag delete missing", "DELETE", "/admin/product-tags/ptag_missing", ADMIN_W, None),
    ("type create", "POST", "/admin/product-types", ADMIN_W, {"value": "case-type"}),
    ("type create external null", "POST", "/admin/product-types?fields=id,value,external_id", ADMIN_W,
     {"value": "case-type-2", "external_id": None}),
    ("type update missing", "POST", "/admin/product-types/ptyp_missing", ADMIN_W, {"value": "x"}),
    ("type delete missing", "DELETE", "/admin/product-types/ptyp_missing", ADMIN_W, None),
    ("collection create", "POST", "/admin/collections", ADMIN_W, {"title": "Case Collection"}),
    ("collection create handle", "POST", "/admin/collections?fields=id,title,handle", ADMIN_W,
     {"title": "Case Two", "handle": "case-two-handle"}),
    ("collection create handle taken", "POST", "/admin/collections", ADMIN_W,
     {"title": "Case Three", "handle": "case-collection"}),
    ("collection create unicode title", "POST", "/admin/collections?fields=id,handle", ADMIN_W,
     {"title": "Colección Única"}),
    ("collection update missing", "POST", "/admin/collections/pcol_missing", ADMIN_W, {"title": "x"}),
    ("collection delete missing", "DELETE", "/admin/collections/pcol_missing", ADMIN_W, None),
    ("product create", "POST", "/admin/products", ADMIN_W,
     simple_product("Case Mug", subtitle="A mug", sales_channels=[{"id": CATALOG_SC}],
                    shipping_profile_id=CATALOG_SP)),
    ("product create unmanaged fields", "POST", "/admin/products?fields=id,title,handle,status,*variants,*options",
     ADMIN_W, {"title": "Case Cup", "status": "published", "description": None,
               "options": [{"title": "Kind", "values": ["Plain"]}],
               "variants": [{"title": "Plain", "sku": "CASE-CUP", "manage_inventory": False, "allow_backorder": True,
                             "options": {"Kind": "Plain"}, "prices": [{"currency_code": "usd", "amount": 7.25}]}]}),
    ("product create handle taken", "POST", "/admin/products?fields=id", ADMIN_W, simple_product("Case Mug")),
    ("product create bad handle", "POST", "/admin/products?fields=id", ADMIN_W,
     simple_product("Case Bad", handle="Case Bad")),
    ("product create no options", "POST", "/admin/products?fields=id", ADMIN_W, {"title": "Case None"}),
    ("product create unknown value", "POST", "/admin/products?fields=id", ADMIN_W,
     {"title": "Case Unknown", "options": [{"title": "Size", "values": ["One"]}],
      "variants": [{"title": "X", "options": {"Size": "X"}, "prices": [{"currency_code": "eur", "amount": 1}]}]}),
    ("product create sku taken", "POST", "/admin/products?fields=id", ADMIN_W,
     {"title": "Case Sku", "options": [{"title": "Size", "values": ["One"]}],
      "variants": [{"title": "One", "sku": "CASE-CUP", "options": {"Size": "One"},
                    "prices": [{"currency_code": "eur", "amount": 1}]}]}),
    ("product create with tag", "POST", "/admin/products?fields=id,handle", ADMIN_W,
     simple_product("Case Tagged", tags=[{"id": V["TAG"]}])),
    ("product create calculated price fields", "POST", "/admin/products?fields=id,*variants.calculated_price",
     ADMIN_W, simple_product("Case Calculated")),
    ("product create no token", "POST", "/admin/products?fields=id", {}, simple_product("Case Anonymous")),
    ("product update missing", "POST", "/admin/products/prod_missing?fields=id", ADMIN_W, {"title": "x"}),
    ("product update options removed", "POST", "/admin/products/prod_missing?fields=id", ADMIN_W,
     {"options": []}),
    ("variant update missing", "POST", "/admin/products/prod_missing/variants/variant_missing?fields=id", ADMIN_W,
     {"title": "x"}),
    ("product delete missing", "DELETE", "/admin/products/prod_missing", ADMIN_W, None),
])

# Admin writes of the settings resources (rust/app/src/admin/{settings,api_key,region}_writes.rs):
# regions, sales channels, shipping profiles and option types, the store, API keys. Named
# zzzzzz- so it records after every other file: no earlier case sees its writes. The cases only
# create entities of their own or touch ids that are not there; nothing of the fixture changes
# (the default channel, the keys and the store are only refused). Chains on entities made during
# the run (updates, deletions, links, a created key used on the Store API) need ids no input can
# name, and a created key's token is random: scenarios/admin-settings.json covers them.
V["SHIPPING_OPTION_TYPE"] = first("shipping_option_type", "code = 'standard'")
write("zzzzzz-admin-settings.jsonl", [
    ("create sales channel", "POST", "/admin/sales-channels", ADMIN,
     {"name": "Andes", "description": "Highlands", "is_disabled": True, "metadata": {"tier": 1}}),
    ("create sales channel fields", "POST", "/admin/sales-channels?fields=id,name,metadata", ADMIN, {"name": "Costa"}),
    ("update sales channel missing", "POST", "/admin/sales-channels/sc_missing", ADMIN, {"name": "x"}),
    ("delete sales channel missing", "DELETE", "/admin/sales-channels/sc_missing", ADMIN, None),
    ("delete default sales channel", "DELETE", "/admin/sales-channels/${SALES_CHANNEL}", ADMIN, None),
    ("create region", "POST", "/admin/regions", ADMIN,
     {"name": " Andes ", "currency_code": "PEN", "countries": ["PE", "cl"], "payment_providers": ["pp_system_default"],
      "is_tax_inclusive": True, "automatic_taxes": False, "metadata": {"a": 1}}),
    ("create region bare", "POST", "/admin/regions?fields=id,name,currency_code,automatic_taxes", ADMIN,
     {"name": "Island", "currency_code": "usd"}),
    ("update region missing", "POST", "/admin/regions/reg_missing", ADMIN, {"name": "x"}),
    ("delete region missing", "DELETE", "/admin/regions/reg_missing", ADMIN, None),
    ("create shipping profile", "POST", "/admin/shipping-profiles", ADMIN,
     {"name": "Fragile", "type": "custom", "metadata": {"care": True}}),
    ("update shipping profile missing", "POST", "/admin/shipping-profiles/sp_missing", ADMIN, {"name": "x"}),
    ("delete shipping profile missing", "DELETE", "/admin/shipping-profiles/sp_missing", ADMIN, None),
    ("list option types", "GET", "/admin/shipping-option-types", ADMIN, None),
    ("list option types page", "GET", "/admin/shipping-option-types?fields=id,code&limit=1&offset=1&order=-code",
     ADMIN, None),
    ("read option type", "GET", "/admin/shipping-option-types/${SHIPPING_OPTION_TYPE}", ADMIN, None),
    ("read option type missing", "GET", "/admin/shipping-option-types/sotype_missing", ADMIN, None),
    ("create option type", "POST", "/admin/shipping-option-types", ADMIN,
     {"label": "Pickup", "code": "pickup", "description": "At the store"}),
    ("update option type missing", "POST", "/admin/shipping-option-types/sotype_missing", ADMIN, {"label": "x"}),
    ("delete option type missing", "DELETE", "/admin/shipping-option-types/sotype_missing", ADMIN, None),
    ("update api key missing", "POST", "/admin/api-keys/apk_missing", ADMIN, {"title": "x"}),
    ("revoke api key missing", "POST", "/admin/api-keys/apk_missing/revoke", ADMIN, {}),
    ("delete api key missing", "DELETE", "/admin/api-keys/apk_missing", ADMIN, None),
    ("delete live publishable key", "DELETE", "/admin/api-keys/${PUBLISHABLE_KEY}", ADMIN, None),
    ("delete live secret key", "DELETE", "/admin/api-keys/${SECRET_KEY}", ADMIN, None),
    ("secret key sales channels", "POST", "/admin/api-keys/${SECRET_KEY}/sales-channels", ADMIN,
     {"add": ["${SALES_CHANNEL}"]}),
    ("update store missing", "POST", "/admin/stores/store_missing", ADMIN, {"name": "x"}),
    # Left to Medusa.
    ("create sales channel no token", "POST", "/admin/sales-channels", {}, {"name": "x"}),
    ("create sales channel unknown key", "POST", "/admin/sales-channels", ADMIN, {"name": "x", "nope": 1}),
    ("create sales channel origin", "POST", "/admin/sales-channels", {**ADMIN, "origin": "http://localhost:9000"},
     {"name": "Origin"}),
    ("create region taken country", "POST", "/admin/regions", ADMIN,
     {"name": "x", "currency_code": "usd", "countries": ["de"]}),
    ("create region unknown country", "POST", "/admin/regions", ADMIN,
     {"name": "x", "currency_code": "usd", "countries": ["zz"]}),
    ("create region unknown provider", "POST", "/admin/regions", ADMIN,
     {"name": "x", "currency_code": "usd", "payment_providers": ["pp_nope"]}),
    ("create region name not a string", "POST", "/admin/regions", ADMIN, {"name": 1, "currency_code": "usd"}),
    ("create shipping profile taken name", "POST", "/admin/shipping-profiles", ADMIN,
     {"name": "Default Shipping Profile", "type": "default"}),
    ("delete shipping profile in use", "DELETE", "/admin/shipping-profiles/${SHIPPING_PROFILE}", ADMIN, None),
    ("delete option type in use", "DELETE", "/admin/shipping-option-types/${SHIPPING_OPTION_TYPE}", ADMIN, None),
    ("create option type null description", "POST", "/admin/shipping-option-types", ADMIN,
     {"label": "x", "code": "x", "description": None}),
    ("revoke api key no token", "POST", "/admin/api-keys/apk_missing/revoke", {}, {}),
    ("revoke api key fractional", "POST", "/admin/api-keys/apk_missing/revoke", ADMIN, {"revoke_in": 1.5}),
    ("update store currencies", "POST", "/admin/stores/store_missing", ADMIN,
     {"supported_currencies": [{"currency_code": "eur"}]}),
])

# Admin inventory writes, reservation and service zone reads (rust/app/src/admin_inventory/).
# Named zzzzzz- to record after every other file (one reset for all), so no earlier case sees its
# writes. Its own
# locations and items are created here; their ids are random, so the chains on them (a level
# created, changed and deleted on a new item and location, the store and a cart seeing the new
# stock) are in scenarios/admin-inventory.json. The level chain here runs on the fixture's
# CAP-ONE item (the draft cap's), which has no level: the level it creates is deleted at the end,
# so later reads see no new stock. The fixture's other items are only read, or sent requests
# Medusa refuses (a level with stock or reservations, a sku that is taken). One level per request:
# two made in one millisecond get ULIDs in no stable order.
V.update({
    "INV_CAP": sql("select id from inventory_item where sku = 'CAP-ONE'"),
    "INV_SHIRT": sql("select id from inventory_item where sku = 'SHIRT-S-BLACK'"),
    "INV_RESERVED": sql("select inventory_item_id from inventory_level where reserved_quantity > 0 "
                        "and deleted_at is null order by id limit 1"),
    "RESERVATION": first("reservation_item"),
    "FULFILLMENT_SET": first("fulfillment_set"),
    "SERVICE_ZONE": first("service_zone"),
})
INV_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
cap_level = "/admin/inventory-items/${INV_CAP}/location-levels/${STOCK_LOCATION}"
write("zzzzzz-admin-inventory.jsonl", [
    ("create location", "POST", "/admin/stock-locations", INV_ADMIN,
     {"name": "  Lima Warehouse ", "metadata": {"zone": "east", "dock": 2},
      "address": {"address_1": "Av. Uno 123", "country_code": "pe", "city": "Lima", "province": None}}),
    ("create location fields", "POST", "/admin/stock-locations?fields=id,name,address.id,address.city", INV_ADMIN,
     {"name": "Overflow"}),
    ("create location upper country", "POST", "/admin/stock-locations?fields=id,address.country_code", INV_ADMIN,
     {"name": "Callao", "address": {"address_1": "Jr. Dos", "country_code": "PE", "metadata": {"a": [1, 2]}}}),
    ("create location address star", "POST", "/admin/stock-locations?fields=id,*address", INV_ADMIN, {"name": "Star"}),
    ("create location unknown key", "POST", "/admin/stock-locations", INV_ADMIN, {"name": "X", "foo": 1}),
    ("create location address id null", "POST", "/admin/stock-locations?fields=id,name", INV_ADMIN,
     {"name": "Null address", "address_id": None}),
    ("create location no name", "POST", "/admin/stock-locations", INV_ADMIN, {"metadata": {}}),
    ("create location no token", "POST", "/admin/stock-locations", {}, {"name": "X"}),
    ("create item", "POST", "/admin/inventory-items", INV_ADMIN,
     {"sku": "ZZ-INV-1", "title": "Spare part", "weight": 120, "requires_shipping": False,
      "metadata": {"origin": "lab", "n": 1.0}}),
    ("create item with a level", "POST", "/admin/inventory-items", INV_ADMIN,
     {"sku": "ZZ-INV-2", "location_levels": [{"location_id": "${STOCK_LOCATION}", "stocked_quantity": 3,
                                             "incoming_quantity": 1}]}),
    ("create item fields", "POST", "/admin/inventory-items?fields=id,sku,stocked_quantity,reserved_quantity",
     INV_ADMIN, {"sku": None, "location_levels": []}),
    ("create item taken sku", "POST", "/admin/inventory-items", INV_ADMIN, {"sku": "SHIRT-S-BLACK"}),
    ("create item decimal weight", "POST", "/admin/inventory-items?fields=id,weight", INV_ADMIN,
     {"sku": "ZZ-INV-3", "weight": 2.5}),
    ("create item unknown key", "POST", "/admin/inventory-items", INV_ADMIN, {"sku": "ZZ-INV-4", "foo": 1}),
    ("create item unknown location", "POST", "/admin/inventory-items", INV_ADMIN,
     {"sku": "ZZ-INV-5", "location_levels": [{"location_id": "sloc_missing"}]}),
    ("create item query", "POST", "/admin/inventory-items?foo=1", INV_ADMIN, {"sku": "ZZ-INV-6"}),
    ("create item customer token", "POST", "/admin/inventory-items", {"authorization": AUTH["authorization"]},
     {"sku": "ZZ-INV-7"}),
    ("create item cookie", "POST", "/admin/inventory-items", {**INV_ADMIN, "cookie": "connect.sid=s%3Anone.x"},
     {"sku": "ZZ-INV-8"}),
    ("create level", "POST", "/admin/inventory-items/${INV_CAP}/location-levels", INV_ADMIN,
     {"location_id": "${STOCK_LOCATION}", "stocked_quantity": 2}),
    ("create level again", "POST", "/admin/inventory-items/${INV_CAP}/location-levels", INV_ADMIN,
     {"location_id": "${STOCK_LOCATION}"}),
    ("create level unknown location", "POST", "/admin/inventory-items/${INV_CAP}/location-levels", INV_ADMIN,
     {"location_id": "sloc_missing"}),
    ("create level unknown item", "POST", "/admin/inventory-items/iitem_missing/location-levels", INV_ADMIN,
     {"location_id": "${STOCK_LOCATION}"}),
    ("update level", "POST", cap_level, INV_ADMIN, {"stocked_quantity": 6, "incoming_quantity": 1}),
    ("update level same", "POST", cap_level, INV_ADMIN, {"stocked_quantity": 6}),
    ("update level empty", "POST", cap_level + "?fields=id,stocked_quantity", INV_ADMIN, {}),
    ("update level fields", "POST", cap_level + "?fields=id,*location_levels", INV_ADMIN, {"incoming_quantity": 4}),
    ("update level decimal", "POST", cap_level + "?fields=id,stocked_quantity", INV_ADMIN, {"stocked_quantity": 2.5}),
    ("update level after decimal", "POST", cap_level, INV_ADMIN, {"stocked_quantity": 0}),
    ("update level reserved key", "POST", cap_level, INV_ADMIN, {"reserved_quantity": 1}),
    ("update level negative", "POST", cap_level, INV_ADMIN, {"stocked_quantity": -1}),
    ("update level unknown", "POST", "/admin/inventory-items/${INV_CAP}/location-levels/sloc_missing", INV_ADMIN,
     {"stocked_quantity": 1}),
    ("update level no token", "POST", cap_level, {}, {"stocked_quantity": 1}),
    ("delete level with stock", "DELETE", "/admin/inventory-items/${INV_SHIRT}/location-levels/${STOCK_LOCATION}",
     INV_ADMIN, None),
    ("delete level with reservations",
     "DELETE", "/admin/inventory-items/${INV_RESERVED}/location-levels/${STOCK_LOCATION}", INV_ADMIN, None),
    ("delete level unknown", "DELETE", "/admin/inventory-items/${INV_CAP}/location-levels/sloc_missing", INV_ADMIN,
     None),
    ("delete level", "DELETE", cap_level, INV_ADMIN, None),
    ("delete level again", "DELETE", cap_level, INV_ADMIN, None),
    ("update item", "POST", "/admin/inventory-items/${INV_CAP}?fields=id,hs_code,width", INV_ADMIN,
     {"hs_code": "6505", "width": 20}),
    ("update item back", "POST", "/admin/inventory-items/${INV_CAP}?fields=id,hs_code,width", INV_ADMIN,
     {"hs_code": None, "width": None}),
    ("update item no change", "POST", "/admin/inventory-items/${INV_CAP}", INV_ADMIN, {"hs_code": None}),
    ("update item taken sku", "POST", "/admin/inventory-items/${INV_CAP}", INV_ADMIN, {"sku": "SHIRT-S-BLACK"}),
    ("update item location levels", "POST", "/admin/inventory-items/${INV_CAP}", INV_ADMIN, {"location_levels": []}),
    ("update item unknown", "POST", "/admin/inventory-items/iitem_missing", INV_ADMIN, {"title": "x"}),
    ("delete item unknown", "DELETE", "/admin/inventory-items/iitem_01NOTINFIXTURE00000000000", INV_ADMIN, None),
    ("delete item query", "DELETE", "/admin/inventory-items/iitem_01NOTINFIXTURE00000000000?x=1", INV_ADMIN, None),
    ("delete item no token", "DELETE", "/admin/inventory-items/${INV_SHIRT}", {}, None),
    ("reservations", "GET", "/admin/reservations", INV_ADMIN, None),
    ("reservations fields", "GET",
     "/admin/reservations?fields=id,quantity,inventory_item.sku,inventory_item.reserved_quantity&limit=1&offset=1",
     INV_ADMIN, None),
    ("reservations item star", "GET", "/admin/reservations?fields=id,*inventory_item", INV_ADMIN, None),
    ("reservations filter", "GET", "/admin/reservations?location_id=${STOCK_LOCATION}", INV_ADMIN, None),
    ("reservation", "GET", "/admin/reservations/${RESERVATION}", INV_ADMIN, None),
    ("reservation fields", "GET", "/admin/reservations/${RESERVATION}?fields=quantity,line_item_id", INV_ADMIN, None),
    ("reservation unknown", "GET", "/admin/reservations/resitem_missing", INV_ADMIN, None),
    ("reservations no token", "GET", "/admin/reservations", {}, None),
    ("inventory after", "GET", "/admin/inventory-items/${INV_CAP}", INV_ADMIN, None),
    ("service zone", "GET", "/admin/fulfillment-sets/${FULFILLMENT_SET}/service-zones/${SERVICE_ZONE}", INV_ADMIN,
     None),
    ("service zone fields", "GET", "/admin/fulfillment-sets/${FULFILLMENT_SET}/service-zones/${SERVICE_ZONE}"
     "?fields=id,name,geo_zones.country_code,geo_zones.type", INV_ADMIN, None),
    ("service zone other set", "GET", "/admin/fulfillment-sets/fuset_missing/service-zones/${SERVICE_ZONE}",
     INV_ADMIN, None),
    ("service zone unknown", "GET", "/admin/fulfillment-sets/${FULFILLMENT_SET}/service-zones/serzo_missing",
     INV_ADMIN, None),
    ("service zone set", "GET", "/admin/fulfillment-sets/${FULFILLMENT_SET}/service-zones/${SERVICE_ZONE}"
     "?fields=id,*fulfillment_set", INV_ADMIN, None),
    ("service zone no token", "GET", "/admin/fulfillment-sets/${FULFILLMENT_SET}/service-zones/${SERVICE_ZONE}",
     {}, None),
])

# Admin writes of promotions, campaigns and price lists (rust/app/src/admin_pricing/). Named
# zzzzzz- to record after every other file (one reset for all), so no other case sees its rows.
# The fixture's promotions (seed-promotions.ts) are updated and deleted here, after the cart
# promotion cases that use them. A row created here has an id no later input can name: updates
# and deletions of created campaigns and price lists, rule batches, and an automatic promotion
# (it makes most cart routes decline in Rust) are chained in scenarios/admin-pricing.json. Each
# request creates at most one row per table: rows created in one millisecond get ULIDs in no
# stable order.
V.update({
    "PROMO_PCT10": first("promotion", "code = 'PCT10'"),
    "PROMO_ORDER15": first("promotion", "code = 'ORDER15'"),
    "PROMO_FIX5EACH": first("promotion", "code = 'FIX5EACH'"),
    "PROMO_DRAFT20": first("promotion", "code = 'DRAFT20'"),
    "PROMO_SHIPFREE": first("promotion", "code = 'SHIPFREE'"),
})
pct = {"type": "percentage", "target_type": "items", "allocation": "across", "value": 12}
write("zzzzzz-admin-pricing.jsonl", [
    # Campaigns
    ("campaign create", "POST", "/admin/campaigns", ADMIN,
     {"name": "Spring", "campaign_identifier": "SPRING-26", "description": "Spring sale",
      "starts_at": "2026-03-01T00:00:00.000Z", "ends_at": "2026-04-01T00:00:00.000Z"}),
    ("campaign create usage budget", "POST", "/admin/campaigns", ADMIN,
     {"name": "Usage", "campaign_identifier": "USAGE-26", "budget": {"type": "usage", "limit": 100}}),
    ("campaign create spend budget fields", "POST", "/admin/campaigns?fields=id,name,budget.type,budget.limit",
     ADMIN, {"name": "Spend", "campaign_identifier": "SPEND-26",
             "budget": {"type": "spend", "currency_code": "eur", "limit": 500}}),
    ("campaign create same identifier", "POST", "/admin/campaigns", ADMIN,
     {"name": "Again", "campaign_identifier": "SPRING-26"}),
    ("campaign create no name", "POST", "/admin/campaigns", ADMIN, {"campaign_identifier": "X-26"}),
    ("campaign create unknown key", "POST", "/admin/campaigns", ADMIN,
     {"name": "X", "campaign_identifier": "X-26", "foo": 1}),
    ("campaign create no token", "POST", "/admin/campaigns", {},
     {"name": "X", "campaign_identifier": "X-26"}),
    ("campaign update missing", "POST", "/admin/campaigns/procamp_missing", ADMIN, {"name": "Y"}),
    ("campaign delete missing", "DELETE", "/admin/campaigns/procamp_missing", ADMIN, None),
    ("campaign promotions missing", "POST", "/admin/campaigns/procamp_missing/promotions", ADMIN,
     {"add": ["${PROMO_PCT10}"]}),
    # Promotions
    ("promotion create percentage", "POST", "/admin/promotions", ADMIN,
     {"code": "NEW12", "type": "standard", "application_method": pct}),
    ("promotion create fixed order active", "POST", "/admin/promotions", ADMIN,
     {"code": "ORDER7", "type": "standard", "status": "active", "is_tax_inclusive": False, "limit": 10,
      "metadata": {"source": "admin", "n": 1},
      "application_method": {"type": "fixed", "target_type": "order", "value": 7, "currency_code": "eur",
                             "description": "Seven off"}}),
    ("promotion create fixed each fields", "POST", "/admin/promotions?fields=id,code,application_method.*", ADMIN,
     {"code": "EACH3", "type": "standard", "status": "active",
      "application_method": {"type": "fixed", "target_type": "items", "allocation": "each", "value": 3,
                             "max_quantity": 2, "currency_code": "eur"}}),
    ("promotion create same code", "POST", "/admin/promotions", ADMIN,
     {"code": "PCT10", "type": "standard", "application_method": pct}),
    ("promotion create percentage over 100", "POST", "/admin/promotions", ADMIN,
     {"code": "BIG", "type": "standard", "application_method": {**pct, "value": 150}}),
    ("promotion create with rules", "POST", "/admin/promotions", ADMIN,
     {"code": "RULED", "type": "standard", "application_method": pct,
      "rules": [{"attribute": "currency_code", "operator": "eq", "values": ["eur"]}]}),
    ("promotion create with campaign", "POST", "/admin/promotions", ADMIN,
     {"code": "CAMPED", "type": "standard", "application_method": pct,
      "campaign": {"name": "Inline", "campaign_identifier": "INLINE-26"}}),
    ("promotion create buyget", "POST", "/admin/promotions", ADMIN,
     {"code": "BUYGET", "type": "buyget", "application_method": pct}),
    ("promotion update limit", "POST", "/admin/promotions/${PROMO_ORDER15}", ADMIN, {"limit": 5}),
    ("promotion update code and metadata", "POST", "/admin/promotions/${PROMO_FIX5EACH}?fields=id,code,metadata",
     ADMIN, {"code": "FIVE-EACH", "metadata": {"note": "renamed"}}),
    ("promotion update value", "POST", "/admin/promotions/${PROMO_PCT10}", ADMIN,
     {"application_method": {"value": 15}}),
    ("promotion update status", "POST", "/admin/promotions/${PROMO_DRAFT20}", ADMIN, {"status": "active"}),
    ("promotion update missing", "POST", "/admin/promotions/promo_missing", ADMIN, {"limit": 5}),
    ("promotion delete", "DELETE", "/admin/promotions/${PROMO_SHIPFREE}", ADMIN, None),
    ("promotion delete missing", "DELETE", "/admin/promotions/promo_missing", ADMIN, None),
    ("promotion delete no token", "DELETE", "/admin/promotions/${PROMO_PCT10}", {}, None),
    ("rules batch", "POST", "/admin/promotions/${PROMO_PCT10}/rules/batch", ADMIN,
     {"create": [{"attribute": "currency_code", "operator": "eq", "values": ["eur"]}]}),
    ("target rules batch missing", "POST", "/admin/promotions/promo_missing/target-rules/batch", ADMIN,
     {"delete": ["prorul_missing"]}),
    ("buy rules batch missing", "POST", "/admin/promotions/promo_missing/buy-rules/batch", ADMIN,
     {"delete": ["prorul_missing"]}),
    ("rule attributes rules", "GET", "/admin/promotions/rule-attribute-options/rules", ADMIN, None),
    ("rule attributes rules fixed", "GET",
     "/admin/promotions/rule-attribute-options/rules?application_method_type=fixed", ADMIN, None),
    ("rule attributes target rules", "GET", "/admin/promotions/rule-attribute-options/target-rules", ADMIN, None),
    ("rule attributes target rules shipping", "GET",
     "/admin/promotions/rule-attribute-options/target-rules?application_method_target_type=shipping_methods",
     ADMIN, None),
    ("rule attributes buy rules buyget", "GET",
     "/admin/promotions/rule-attribute-options/buy-rules?promotion_type=buyget", ADMIN, None),
    ("rule attributes underscored", "GET", "/admin/promotions/rule-attribute-options/target_rules", ADMIN, None),
    ("rule attributes invalid", "GET", "/admin/promotions/rule-attribute-options/nope", ADMIN, None),
    ("rule attributes no token", "GET", "/admin/promotions/rule-attribute-options/rules", {}, None),
    ("rule values region", "GET", "/admin/promotions/rule-value-options/rules/region", ADMIN, None),
    # Price lists
    ("price list create", "POST", "/admin/price-lists", ADMIN,
     {"title": "VIP", "description": "For VIPs", "status": "active", "type": "sale"}),
    ("price list create rule draft", "POST", "/admin/price-lists", ADMIN,
     {"title": "Groups", "description": "One group", "type": "override",
      "starts_at": "2026-01-01T00:00:00.000Z", "rules": {"customer.groups.id": ["cusgroup_one"]},
      "metadata": {"a": 1}}),
    ("price list create with prices", "POST", "/admin/price-lists", ADMIN,
     {"title": "Priced", "description": "x", "prices": [
         {"currency_code": "eur", "amount": 9, "variant_id": "${VARIANT}"}]}),
    ("price list create no description", "POST", "/admin/price-lists", ADMIN, {"title": "x"}),
    ("price list update missing", "POST", "/admin/price-lists/plist_missing", ADMIN, {"title": "y"}),
    ("price list delete missing", "DELETE", "/admin/price-lists/plist_missing", ADMIN, None),
    ("price list prices batch missing", "POST", "/admin/price-lists/plist_missing/prices/batch", ADMIN,
     {"delete": ["price_missing"]}),
    ("price list products missing", "POST", "/admin/price-lists/plist_missing/products", ADMIN,
     {"remove": ["prod_missing"]}),
    ("price lists after", "GET", "/admin/price-lists?fields=id,title,status,type,rules_count", ADMIN, None),
    ("promotions after", "GET", "/admin/promotions?fields=id,code,status,limit,application_method.value", ADMIN, None),
    ("campaigns after", "GET", "/admin/campaigns?fields=id,name,campaign_identifier,budget.type", ADMIN, None),
])

# The remaining Admin API reads that are not orders nor taxes (rust/app/src/admin/{locales,
# translations,payments,workflow_executions,layouts}.rs), with the fixture admin's token. Only
# reads of rows no other input writes: the fixture's locales, its payment (no input before this
# file completes a cart) and its one workflow execution (complete-cart). The workflow execution
# list, whose count grows with every cart Medusa completes, and the shapes that need rows the
# fixture has not (layout configurations, translations, captures, refunds) are compared with
# scenarios/reads-admin-misc.txt (rust/research/admin-misc.md).
V["PAYMENT"] = first("payment")
V["WF_EXEC"] = sql("select id from workflow_execution where workflow_id = 'complete-cart' order by id limit 1")
V["WF_TX"] = sql(f"select transaction_id from workflow_execution where id = '{V['WF_EXEC']}'")
wf = "/admin/workflows-executions"
write("zz-admin-misc.jsonl", [
    ("locales", "GET", "/admin/locales", ADMIN, None),
    ("locales page", "GET", "/admin/locales?limit=2&offset=50", ADMIN, None),
    ("locales past the end", "GET", "/admin/locales?offset=60", ADMIN, None),
    ("locales fields", "GET", "/admin/locales?fields=id,code&limit=2", ADMIN, None),
    ("locales one field", "GET", "/admin/locales?fields=name&limit=3", ADMIN, None),
    ("locales plus field", "GET", "/admin/locales?fields=%2Bcreated_at&limit=2", ADMIN, None),
    ("locales minus field", "GET", "/admin/locales?fields=-name&limit=2", ADMIN, None),
    ("locales star", "GET", "/admin/locales?fields=*&limit=2", ADMIN, None),
    ("locales order code desc", "GET", "/admin/locales?order=-code&limit=3", ADMIN, None),
    ("locales order name", "GET", "/admin/locales?order=name&limit=3", ADMIN, None),
    ("locales q", "GET", "/admin/locales?q=span", ADMIN, None),
    ("locales code filter", "GET", "/admin/locales?code=en-US", ADMIN, None),
    ("locales limit zero", "GET", "/admin/locales?limit=0", ADMIN, None),
    ("locales no token", "GET", "/admin/locales", {}, None),
    ("locales customer token", "GET", "/admin/locales", customer_token, None),
    ("locale", "GET", "/admin/locales/en-US", ADMIN, None),
    ("locale upper case", "GET", "/admin/locales/EN-US", ADMIN, None),
    ("locale unknown", "GET", "/admin/locales/zz-ZZ", ADMIN, None),
    ("locale fields", "GET", "/admin/locales/en-US?fields=id,code,created_at", ADMIN, None),
    ("locale star", "GET", "/admin/locales/en-US?fields=*", ADMIN, None),
    ("locale unknown key", "GET", "/admin/locales/en-US?x=1", ADMIN, None),
    ("locale no token", "GET", "/admin/locales/en-US", {}, None),
    ("translations", "GET", "/admin/translations", ADMIN, None),
    ("translations fields", "GET", "/admin/translations?fields=id,translations,translated_field_count", ADMIN, None),
    ("translations order", "GET", "/admin/translations?order=-locale_code", ADMIN, None),
    ("translations filter", "GET", "/admin/translations?locale_code=es-ES", ADMIN, None),
    ("translations settings", "GET", "/admin/translations/settings", ADMIN, None),
    ("payments", "GET", "/admin/payments", ADMIN, None),
    ("payments fields", "GET", "/admin/payments?fields=id,amount,raw_amount,data,provider_id,created_at", ADMIN, None),
    ("payments star relations", "GET", "/admin/payments?fields=*captures,*refunds", ADMIN, None),
    ("payments collection", "GET", "/admin/payments?fields=id,payment_collection.id", ADMIN, None),
    ("payments session", "GET", "/admin/payments?fields=id,payment_session.id", ADMIN, None),
    ("payments bare level", "GET", "/admin/payments?fields=id,refunds.refund_reason.*", ADMIN, None),
    ("payments order amount", "GET", "/admin/payments?order=-amount", ADMIN, None),
    ("payments page past the end", "GET", "/admin/payments?limit=1&offset=1", ADMIN, None),
    ("payments id filter", "GET", "/admin/payments?id=${PAYMENT}", ADMIN, None),
    ("payments customer token", "GET", "/admin/payments", customer_token, None),
    ("payment", "GET", "/admin/payments/${PAYMENT}", ADMIN, None),
    ("payment fields", "GET", "/admin/payments/${PAYMENT}?fields=id,amount,captures.amount", ADMIN, None),
    ("payment unknown", "GET", "/admin/payments/nope", ADMIN, None),
    ("payment no token", "GET", "/admin/payments/${PAYMENT}", {}, None),
    ("execution", "GET", f"{wf}/${{WF_EXEC}}", ADMIN, None),
    ("execution fields", "GET", f"{wf}/${{WF_EXEC}}?fields=id,state", ADMIN, None),
    ("execution field without id", "GET", f"{wf}/${{WF_EXEC}}?fields=state", ADMIN, None),
    ("execution context", "GET",
     f"{wf}/${{WF_EXEC}}?fields=id,workflow_id,run_id,retention_time,context,execution,deleted_at", ADMIN, None),
    ("execution created at", "GET", f"{wf}/${{WF_EXEC}}?fields=id,created_at", ADMIN, None),
    ("execution unknown", "GET", f"{wf}/wf_exec_nope", ADMIN, None),
    ("execution unknown fields", "GET", f"{wf}/wf_exec_nope?fields=id", ADMIN, None),
    ("execution by transaction", "GET", f"{wf}/complete-cart/${{WF_TX}}?fields=id,state", ADMIN, None),
    ("execution other transaction", "GET", f"{wf}/complete-cart/nope?fields=id,transaction_id", ADMIN, None),
    ("execution unknown workflow", "GET", f"{wf}/nope/nope?fields=id", ADMIN, None),
    ("execution by transaction defaults", "GET", f"{wf}/complete-cart/${{WF_TX}}", ADMIN, None),
    ("execution no token", "GET", f"{wf}/${{WF_EXEC}}?fields=id", {}, None),
    ("executions filter", "GET", f"{wf}?workflow_id=nope&fields=id", ADMIN, None),
    ("layout configurations", "GET", "/admin/layouts/configurations", ADMIN, None),
    ("layout configurations fields", "GET", "/admin/layouts/configurations?fields=id,zone", ADMIN, None),
    ("layout configurations filter", "GET", "/admin/layouts/configurations?zone=order.list", ADMIN, None),
    ("layout configurations no token", "GET", "/admin/layouts/configurations", {}, None),
    ("layout zone configuration", "GET", "/admin/layouts/product.list/configuration", ADMIN, None),
    ("feature flags", "GET", "/admin/feature-flags", ADMIN, None),
    ("plugins", "GET", "/admin/plugins", ADMIN, None),
    ("property labels", "GET", "/admin/property-labels", ADMIN, None),
    ("index details", "GET", "/admin/index/details", ADMIN, None),
    ("upload unknown", "GET", "/admin/uploads/nope", ADMIN, None),
    ("draft orders", "GET", "/admin/draft-orders", ADMIN, None),
])

# The rest of the Store API and the admin user's auth (rust/app/src/store/returns.rs, locales.rs,
# search.rs, shipping_calculate.rs, payment_session_update.rs; auth_routes.rs and auth_reset.rs
# for the `user` actor). Nothing here writes a row or publishes an event (refusals, reads, a
# session in Redis), so the file records early, right after account.jsonl, where the effects
# since the reset are empty: recorded last, every case carried the item rows of the carts merged
# by zz-cart-zmerge, whose order (ULIDs made in one millisecond) did not hold between the
# recording and the replay. The writes are in scenarios/returns.json (a return Medusa accepts,
# the refusals Medusa leaves rows behind for) and scenarios/store-rest.json (a session update,
# a user's registration, password reset and update).
V["ORDER_ITEM"] = sql(f"select item_id from order_item where order_id = '{V['ORDER']}' order by item_id limit 1")
V["SESSION_DONE"] = sql("select id from payment_session where status = 'authorized' order by id limit 1")
V["SESSION_COLLECTION"] = sql(f"select payment_collection_id from payment_session where id = '{V['SESSION_DONE']}'")
V["SHOPPER_EMAIL"] = sql(f"select email from customer where id = '{V['CUSTOMER']}'")
V["ADMIN_USER"] = first('"user"')
V["ADMIN_IDENTITY"] = sql(f"select id from auth_identity where app_metadata->>'user_id' = '{V['ADMIN_USER']}'")
returns = "/store/returns"


def return_body(*items, **extra):
    return {"order_id": "${ORDER}", "items": list(items), "return_shipping": {"option_id": "${SO_STANDARD}"},
            **extra}


admin_token = bearer({
    "actor_id": V["ADMIN_USER"], "actor_type": "user", "auth_identity_id": V["ADMIN_IDENTITY"],
    "auth_provider": "emailpass", "mfa_enabled": False, "mfa_challenge_completed_at": None,
    "app_metadata": {"user_id": V["ADMIN_USER"]}, "user_metadata": {}, "iat": 1796400000, "exp": 4102444800,
})


def user_reset(**claims):
    return bearer({"entity_id": "zzzzzz-user-1@example.com", "provider": "emailpass", "actor_type": "user",
                   "purpose": "reset", "iat": 1796400000, "exp": 4102444800,
                   "jti": "00000000-0000-4000-8000-000000000001", **claims})


session_update = "/store/payment-collections/%s/payment-sessions/%s"
search = "/store/search"
calc = "/store/shipping-options/%s/calculate"
write("account-store-rest.jsonl", [
    ("return order missing", "POST", returns, KEY,
     {**return_body({"id": "${ORDER_ITEM}", "quantity": 1}), "order_id": "order_missing"}),
    ("return items not in order", "POST", returns, KEY,
     return_body({"id": "x", "quantity": 1}, {"id": "${ORDER_ITEM}", "quantity": 1}, {"id": "y", "quantity": 1},
                 {"id": "x", "quantity": 2})),
    ("return reason missing", "POST", returns, KEY,
     return_body({"id": "${ORDER_ITEM}", "quantity": 1, "reason_id": "rr_missing", "note": "n"}, note="late")),
    ("return logged in", "POST", returns, AUTH, return_body({"id": "nope", "quantity": 1})),
    ("return unknown key", "POST", returns, KEY, return_body({"id": "nope", "quantity": 1}, refund_amount=1)),
    ("return quantity zero", "POST", returns, KEY, return_body({"id": "nope", "quantity": 0})),
    ("return with query", "POST", returns + "?fields=id", KEY, return_body({"id": "nope", "quantity": 1})),
    ("return no key", "POST", returns, {}, return_body({"id": "nope", "quantity": 1})),
    ("locales", "GET", "/store/locales", KEY, None),
    ("locales with query", "GET", "/store/locales?locale=en-US", KEY, None),
    ("locales no key", "GET", "/store/locales", {}, None),
    ("search one query", "POST", search, KEY, {"entity": "product", "fields": ["id"]}),
    ("search batch", "POST", search, AUTH,
     {"queries": [{"entity": "product", "filters": {"q": "shirt", "status": {"$in": ["published"]}},
                   "pagination": {"take": 20, "order": {"title": "asc"}}}, {"entity": "category"}]}),
    ("search free text key", "POST", search, KEY, {"entity": "product", "q": "shirt"}),
    ("search empty body", "POST", search, KEY, {}),
    ("search too many", "POST", search, KEY, {"entity": "product", "pagination": {"take": 101}}),
    ("calculate manual option", "POST", calc % "${SO_STANDARD}", KEY, {"cart_id": "${CART_EMPTY}"}),
    ("calculate unknown option", "POST", calc % "so_missing", KEY, {"cart_id": "${CART_EMPTY}", "data": {"a": 1}}),
    ("calculate unknown key", "POST", calc % "${SO_STANDARD}", KEY, {"cart_id": "${CART_EMPTY}", "extra": 1}),
    ("calculate with fields", "POST", calc % "${SO_STANDARD}" + "?fields=id", KEY, {"cart_id": "${CART_EMPTY}"}),
    ("session update authorized", "POST", session_update % ("${SESSION_COLLECTION}", "${SESSION_DONE}"), KEY,
     {"client_data": {"card": "x"}}),
    ("session update other collection", "POST", session_update % ("pay_col_missing", "${SESSION_DONE}"), KEY,
     {"client_data": {}}),
    ("session update unknown session", "POST", session_update % ("${SESSION_COLLECTION}", "payses_missing"), KEY,
     {"client_data": {}}),
    ("session update bad body", "POST", session_update % ("${SESSION_COLLECTION}", "${SESSION_DONE}"), KEY,
     {"client_data": "x"}),
    ("session update logged in", "POST", session_update % ("${SESSION_COLLECTION}", "${SESSION_DONE}"), AUTH,
     {"client_data": {}}),
    ("user register customer email", "POST", "/auth/user/emailpass/register", KEY,
     creds("${SHOPPER_EMAIL}", "ten blue owls")),
    ("user register admin email wrong password", "POST", "/auth/user/emailpass/register", KEY,
     creds("admin@example.com", "ten blue owls")),
    ("user register no password", "POST", "/auth/user/emailpass/register", KEY, {"email": "zzzzzz-user-1@example.com"}),
    ("user reset unknown", "POST", "/auth/user/emailpass/reset-password", KEY,
     {"identifier": "zzzzzz-user-0@example.com"}),
    ("user update unknown reset token", "POST", "/auth/user/emailpass/update", user_reset(),
     {"password": "eleven blue owls"}),
    ("user update customer reset token", "POST", "/auth/user/emailpass/update", user_reset(actor_type="customer"),
     {"password": "eleven blue owls"}),
    ("user refresh", "POST", "/auth/token/refresh", admin_token, None),
    ("user session", "POST", "/auth/session", admin_token, None),
])

# Admin writes of customers, groups, users and invites (rust/app/src/admin_customers/writes.rs,
# admin/users_writes.rs). Named zzzzzz- to record after every other file, so no other case sees
# its writes; it touches the fixture's two guests (SHOPPER gets addresses, BUYER is updated and,
# last, deleted) and the admin user, with emails of its own. Ids created here cannot be named by a
# later request (they differ between runs): updating or deleting a created address, group or
# invite, the group batches, an invite's token and accepting it are chained in
# scenarios/admin-customers.json. The fixture has no group and no invite.
V["SHOPPER"] = first("customer", "email = 'shopper@example.com'")
V["BUYER"] = first("customer", "email = 'buyer@example.com'")
V["ADMIN_USER"] = ADMIN_USER
acw = "/admin/customers"
write("zzzzzz-admin-customers-w.jsonl", [
    ("create customer", "POST", acw, ADMIN,
     {"email": "zz-acw-1@example.com", "first_name": "Zoe", "last_name": "Vega", "phone": "+51 1 555 0199",
      "company_name": "Vega SAC", "metadata": {"tier": 2.0, "tags": ["a"], "n": {"x": None}}}),
    ("create customer fields", "POST", acw + "?fields=id,email,created_by,has_account", ADMIN,
     {"email": "zz-acw-2@example.com"}),
    ("create customer guest email taken", "POST", acw, ADMIN, {"email": "zz-acw-1@example.com"}),
    ("create customer null name", "POST", acw, ADMIN, {"email": "zz-acw-3@example.com", "first_name": None}),
    ("create customer unknown key", "POST", acw, ADMIN, {"email": "zz-acw-3@example.com", "x": 1}),
    ("create customer bad email", "POST", acw, ADMIN, {"email": "nope"}),
    ("create customer additional data", "POST", acw, ADMIN,
     {"email": "zz-acw-3@example.com", "additional_data": {"a": 1}}),
    ("create customer no token", "POST", acw, {}, {"email": "zz-acw-3@example.com"}),
    ("create customer customer token", "POST", acw, customer_token, {"email": "zz-acw-3@example.com"}),
    ("create customer query", "POST", acw + "?x=1", ADMIN, {"email": "zz-acw-3@example.com"}),
    ("update guest", "POST", acw + "/${BUYER}", ADMIN,
     {"first_name": "Bea", "last_name": "Ruiz", "metadata": {"a": 1, "b": "x"}}),
    ("update guest merge metadata", "POST", acw + "/${BUYER}?fields=id,first_name,metadata", ADMIN,
     {"metadata": {"a": "", "c": [1.5]}}),
    ("update guest unchanged", "POST", acw + "/${BUYER}", ADMIN, {"first_name": "Bea"}),
    ("update guest email taken", "POST", acw + "/${BUYER}", ADMIN, {"email": "shopper@example.com"}),
    ("update guest email", "POST", acw + "/${BUYER}?fields=id,email", ADMIN, {"email": "zz-acw-buyer@example.com"}),
    ("update guest null phone", "POST", acw + "/${BUYER}?fields=id,phone,company_name", ADMIN,
     {"phone": None, "company_name": "Ruiz EIRL"}),
    ("update guest metadata empty", "POST", acw + "/${BUYER}", ADMIN, {"metadata": {}}),
    ("update missing customer", "POST", acw + "/cus_missing", ADMIN, {"first_name": "X"}),
    ("update customer no token", "POST", acw + "/${BUYER}", {}, {"first_name": "X"}),
    ("add address", "POST", acw + "/${SHOPPER}/addresses?fields=id,email,*addresses", ADMIN,
     {"address_name": "Casa", "address_1": "Jr. Lampa 1", "city": "Lima", "country_code": "pe",
      "is_default_billing": True, "metadata": {"floor": 2}}),
    ("add address default shipping", "POST", acw + "/${SHOPPER}/addresses?fields=id", ADMIN,
     {"address_1": "Jr. Lampa 2", "is_default_shipping": True}),
    ("add address missing customer", "POST", acw + "/cus_missing/addresses", ADMIN, {"address_1": "x"}),
    ("add address unknown key", "POST", acw + "/${SHOPPER}/addresses", ADMIN, {"street": "x"}),
    ("update address of another customer", "POST", acw + "/${SHOPPER}/addresses/${ADDRESS_WORK}", ADMIN,
     {"city": "Cusco"}),
    ("update address missing", "POST", acw + "/${SHOPPER}/addresses/cuaddr_missing", ADMIN, {"city": "Cusco"}),
    ("delete address missing", "DELETE", acw + "/${SHOPPER}/addresses/cuaddr_missing", ADMIN, None),
    ("delete address of another customer", "DELETE", acw + "/${SHOPPER}/addresses/${ADDRESS_WORK}", ADMIN,
     None),
    ("customer groups missing group", "POST", acw + "/${SHOPPER}/customer-groups", ADMIN,
     {"add": ["cusgroup_missing"]}),
    ("create group", "POST", "/admin/customer-groups", ADMIN, {"name": "zz-acw VIP", "metadata": {"level": 1}}),
    ("create group fields", "POST", "/admin/customer-groups?fields=id,name,created_by,*customers", ADMIN,
     {"name": "zz-acw Wholesale"}),
    ("create group name taken", "POST", "/admin/customer-groups", ADMIN, {"name": "zz-acw VIP"}),
    ("create group no name", "POST", "/admin/customer-groups", ADMIN, {"metadata": {}}),
    ("update missing group", "POST", "/admin/customer-groups/cusgroup_missing", ADMIN, {"name": "x"}),
    ("delete missing group", "DELETE", "/admin/customer-groups/cusgroup_missing", ADMIN, None),
    ("group customers missing group", "POST", "/admin/customer-groups/cusgroup_missing/customers", ADMIN,
     {"add": ["${SHOPPER}"]}),
    ("update admin user", "POST", "/admin/users/${ADMIN_USER}", ADMIN,
     {"first_name": "Ada", "last_name": "Lov", "metadata": {"desk": 4}}),
    ("update admin user fields", "POST", "/admin/users/${ADMIN_USER}?fields=id,first_name,avatar_url,metadata",
     ADMIN, {"avatar_url": "https://example.com/a.png", "metadata": {"desk": "", "floor": 1}}),
    ("update admin user unchanged", "POST", "/admin/users/${ADMIN_USER}", ADMIN, {"first_name": "Ada"}),
    ("update missing user", "POST", "/admin/users/user_missing", ADMIN, {"first_name": "X"}),
    ("update user email", "POST", "/admin/users/${ADMIN_USER}", ADMIN, {"email": "x@example.com"}),
    ("delete self", "DELETE", "/admin/users/${ADMIN_USER}", ADMIN, None),
    ("delete missing user", "DELETE", "/admin/users/user_missing", ADMIN, None),
    ("invites", "GET", "/admin/invites", ADMIN, None),
    ("invites fields", "GET", "/admin/invites?fields=id,email&limit=5", ADMIN, None),
    ("invite missing", "GET", "/admin/invites/invite_missing", ADMIN, None),
    ("delete invite missing", "DELETE", "/admin/invites/invite_missing", ADMIN, None),
    ("resend invite missing", "POST", "/admin/invites/invite_missing/resend", ADMIN, None),
    ("create invite unknown key", "POST", "/admin/invites", ADMIN, {"email": "zz-acw-inv@example.com", "x": 1}),
    ("create invite existing user", "POST", "/admin/invites", ADMIN, {"email": "admin@example.com"}),
    ("accept invite no token", "POST", "/admin/invites/accept", {}, {"first_name": "X"}),
    ("delete guest", "DELETE", acw + "/${BUYER}", ADMIN, None),
    ("delete guest again", "DELETE", acw + "/${BUYER}", ADMIN, None),
    ("delete missing customer", "DELETE", acw + "/cus_missing", ADMIN, None),
    ("read deleted guest", "GET", acw + "/${BUYER}", ADMIN, None),
])

# Orders with their totals (rust/app/src/order_totals.rs, store/orders.rs, admin/orders.rs): the
# fixture's order (CART_DONE's) read by the Store API's detail and list (its guest customer's
# token: Medusa's authenticate does not look the actor up) and by the Admin API's list, detail,
# preview and changes, then what those routes leave to Medusa. Named a- so it records first (one
# reset for all): it only reads the fixture's order, which no file changes (zzzzz-complete
# completes its cart again, which writes nothing), and a case's effects are everything written
# since the reset: at the end of the run they hold rows whose sorted order changes between runs
# (ids made in one millisecond), at the start nothing. Orders created
# during the run (a customer's list with several, an order created in Rust answered with its
# default fields) are checked by scenarios/orders.json.
ORDERS_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
o = "/store/orders/${ORDER}"
ao = "/admin/orders/${ORDER}"
write("a-orders.jsonl", [
    ("order other totals", "GET", o + "?fields=summary,total,item_discount_total,shipping_discount_total,"
     "gift_card_total,payment_status", KEY, None),
    ("order a total alone", "GET", o + "?fields=id,item_discount_total", KEY, None),
    ("order totals and columns", "GET", o + "?fields=email,original_total,original_item_tax_total,"
     "credit_line_total,discount_subtotal,display_id,fulfillment_status", KEY, None),
    ("order default and customer", "GET", o + "?fields=%2Bcustomer_id,%2Bsales_channel_id", KEY, None),
    ("order items alone", "GET", o + "?fields=id,total,*items", KEY, None),
    ("order addresses alone", "GET", o + "?fields=id,total,*shipping_address", KEY, None),
    ("complete done cart totals", "POST", "/store/carts/${CART_DONE}/complete?fields=id,total,summary,"
     "shipping_total", KEY, None),
    ("list default", "GET", "/store/orders", DONE, None),
    ("list totals", "GET", "/store/orders?fields=id,subtotal,shipping_total,item_total,summary", DONE, None),
    ("list a page past the end", "GET", "/store/orders?limit=1&offset=3", DONE, None),
    ("list status filter", "GET", "/store/orders?status=pending", DONE, None),
    ("list with items", "GET", "/store/orders?fields=id,*items", DONE, None),
    ("list ordered", "GET", "/store/orders?order=-created_at", DONE, None),
    ("admin list default", "GET", "/admin/orders", ORDERS_ADMIN, None),
    ("admin list fields", "GET", "/admin/orders?fields=id,email,total,summary,item_discount_total,"
     "no_notification,fulfilled_total", ORDERS_ADMIN, None),
    ("admin list page", "GET", "/admin/orders?limit=1&offset=1", ORDERS_ADMIN, None),
    ("admin list search", "GET", "/admin/orders?q=buyer", ORDERS_ADMIN, None),
    ("admin list ordered", "GET", "/admin/orders?order=display_id", ORDERS_ADMIN, None),
    ("admin list relations", "GET", "/admin/orders?fields=id,*items", ORDERS_ADMIN, None),
    ("admin list no token", "GET", "/admin/orders", {}, None),
    ("admin list customer token", "GET", "/admin/orders", {"authorization": f"Bearer {V['TOKEN']}"}, None),
    ("admin order default", "GET", ao, ORDERS_ADMIN, None),
    ("admin order plus fields", "GET", ao + "?fields=%2Bemail,%2Bcustomer_id", ORDERS_ADMIN, None),
    ("admin order columns", "GET", ao + "?fields=id,email,locale,version,summary,total,no_notification",
     ORDERS_ADMIN, None),
    ("admin order version", "GET", ao + "?version=1", ORDERS_ADMIN, None),
    ("admin order missing", "GET", "/admin/orders/order_missing", ORDERS_ADMIN, None),
    ("admin order no token", "GET", ao, {}, None),
    ("admin preview", "GET", ao + "/preview", ORDERS_ADMIN, None),
    ("admin preview fields", "GET", ao + "/preview?fields=id", ORDERS_ADMIN, None),
    ("admin preview missing", "GET", "/admin/orders/order_missing/preview", ORDERS_ADMIN, None),
    ("admin preview unknown query", "GET", ao + "/preview?limit=1", ORDERS_ADMIN, None),
    ("admin changes", "GET", ao + "/changes", ORDERS_ADMIN, None),
    ("admin changes missing order", "GET", "/admin/orders/order_missing/changes", ORDERS_ADMIN, None),
    ("admin changes fields", "GET", ao + "/changes?fields=id,status", ORDERS_ADMIN, None),
    ("admin changes no token", "GET", ao + "/changes", {}, None),
])

# Order edits and order changes (rust/app/src/admin/order_edits.rs on order_changes.rs), on the
# fixture's order (two items, no tax line, promotion or fulfillment). Named zzzzzzz- so it records
# after every other file (one reset for all): the refusals first (no active change, missing
# order, bodies and credentials left to Medusa), then one edit: begun, refused a second time,
# previewed, one quantity changed and requested in Rust, then a metadata change, a second
# request and the cancellation left to Medusa, which leaves the order with no active change and
# its version as it was. Edits on orders created during the run (several changes, confirmation,
# a cancellation answered in Rust, added items) are checked by scenarios/order-edits.json.
V["ORDER_ITEM"] = sql(
    "select i.item_id from order_item i join \"order\" o on o.id = i.order_id and o.version = i.version "
    f"where o.id = '{V['ORDER']}' and i.deleted_at is null order by i.item_id limit 1")
oe = "/admin/order-edits/${ORDER}"
write("zzzzzzz-order-edits.jsonl", [
    ("begin missing order", "POST", "/admin/order-edits", ADMIN, {"order_id": "order_missing"}),
    ("begin no token", "POST", "/admin/order-edits", {}, {"order_id": "${ORDER}"}),
    ("begin unknown key", "POST", "/admin/order-edits", ADMIN, {"order_id": "${ORDER}", "nope": 1}),
    ("begin with a query", "POST", "/admin/order-edits?fields=id", ADMIN, {"order_id": "order_missing"}),
    ("cancel no edit", "DELETE", oe, ADMIN, None),
    ("request no edit", "POST", oe + "/request", ADMIN, {}),
    ("confirm no edit", "POST", oe + "/confirm", ADMIN, None),
    ("add items no edit", "POST", oe + "/items", ADMIN, {"items": [{"variant_id": "${VARIANT}", "quantity": 1}]}),
    ("update action no edit", "POST", oe + "/items/ordchact_missing", ADMIN, {"quantity": 2}),
    ("remove action no edit", "DELETE", oe + "/items/ordchact_missing", ADMIN, None),
    ("quantity no edit", "POST", oe + "/items/item/${ORDER_ITEM}", ADMIN, {"quantity": 2}),
    ("request missing order", "POST", "/admin/order-edits/order_missing/request", ADMIN, {}),
    ("cancel missing order", "DELETE", "/admin/order-edits/order_missing", ADMIN, None),
    ("quantity missing order", "POST", "/admin/order-edits/order_missing/items/item/${ORDER_ITEM}", ADMIN,
     {"quantity": 2}),
    ("order change missing", "POST", "/admin/order-changes/ordch_missing", ADMIN, {"internal_note": "x"}),
    ("order change carry over", "POST", "/admin/order-changes/ordch_missing", ADMIN,
     {"carry_over_promotions": True}),
    ("begin", "POST", "/admin/order-edits", ADMIN, {"order_id": "${ORDER}", "description": "phone call"}),
    ("begin again", "POST", "/admin/order-edits", ADMIN, {"order_id": "${ORDER}"}),
    ("preview with the edit", "GET", "/admin/orders/${ORDER}/preview", ADMIN, None),
    ("quantity", "POST", oe + "/items/item/${ORDER_ITEM}", ADMIN, {"quantity": 4, "internal_note": "more"}),
    ("request", "POST", oe + "/request", ADMIN, {}),
    ("quantity with metadata", "POST", oe + "/items/item/${ORDER_ITEM}", ADMIN,
     {"quantity": 3, "metadata": {"a": 1}}),
    ("request with metadata", "POST", oe + "/request", ADMIN, {}),
    ("cancel with actions", "DELETE", oe, ADMIN, None),
])

# The order lifecycle and fulfillments (rust/app/src/admin/order_lifecycle.rs, fulfillments.rs):
# the line items of an order, the update, archive, complete and fulfillment routes. The fixture's
# order is read by a-orders and must stay as the fixture has it, so here only what writes nothing:
# reads, and the requests Medusa refuses before writing (bad bodies, refused actions, unknown
# orders, no credential). The fixture's order has two line items, whose rows Medusa reads with no
# ORDER BY: its line items go to Medusa. The writes Rust answers (updates, archive, complete,
# fulfillments) are chained on orders made during the run in scenarios/order-lifecycle.json.
LIFE_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
lo = "/admin/orders/${ORDER}"
V["ORDER_ITEM"] = sql(f"select item_id from order_item where order_id = '{V['ORDER']}' and deleted_at is null order by id limit 1")
write("zzzzzzz-order-lifecycle.jsonl", [
    ("line items of a missing order", "GET", "/admin/orders/order_missing/line-items", LIFE_ADMIN, None),
    ("line items of a missing order with fields", "GET", "/admin/orders/order_missing/line-items?fields=id,quantity",
     LIFE_ADMIN, None),
    ("line items of two items", "GET", lo + "/line-items", LIFE_ADMIN, None),
    ("line items fields of two items", "GET", lo + "/line-items?fields=id,item.title", LIFE_ADMIN, None),
    ("line items by item id", "GET", lo + "/line-items?item_id=${ORDER_ITEM}", LIFE_ADMIN, None),
    ("line items by version", "GET", lo + "/line-items?version=1", LIFE_ADMIN, None),
    ("line items no token", "GET", lo + "/line-items", {}, None),
    ("line items customer token", "GET", lo + "/line-items", {"authorization": f"Bearer {V['TOKEN']}"}, None),
    ("shipping options of the order", "GET", lo + "/shipping-options", LIFE_ADMIN, None),
    ("update a bad email", "POST", lo, LIFE_ADMIN, {"email": "not-an-email"}),
    ("update an unknown key", "POST", lo, LIFE_ADMIN, {"note": "x"}),
    ("update a missing order", "POST", "/admin/orders/order_missing", LIFE_ADMIN, {"metadata": {"a": 1}}),
    ("update the country", "POST", lo, LIFE_ADMIN, {"shipping_address": {"country_code": "fr"}}),
    ("update no token", "POST", lo, {}, {"metadata": {"a": 1}}),
    ("archive a pending order", "POST", lo + "/archive", LIFE_ADMIN, None),
    ("archive a missing order", "POST", "/admin/orders/order_missing/archive", LIFE_ADMIN, None),
    ("archive no token", "POST", lo + "/archive", {}, None),
    ("complete an unknown key", "POST", lo + "/complete", LIFE_ADMIN, {"note": "x"}),
    ("complete a missing order", "POST", "/admin/orders/order_missing/complete", LIFE_ADMIN, None),
    ("complete no token", "POST", lo + "/complete", {}, None),
    ("fulfill no items", "POST", lo + "/fulfillments", LIFE_ADMIN, {"items": []}),
    ("fulfill a missing order", "POST", "/admin/orders/order_missing/fulfillments", LIFE_ADMIN,
     {"items": [{"id": "${ORDER_ITEM}", "quantity": 1}]}),
    ("fulfill no token", "POST", lo + "/fulfillments", {}, {"items": [{"id": "${ORDER_ITEM}", "quantity": 1}]}),
    ("fulfill an unknown key", "POST", lo + "/fulfillments", LIFE_ADMIN,
     {"items": [{"id": "${ORDER_ITEM}", "quantity": 1}], "note": "x"}),
])

# Admin payment writes and order transfers (rust/app/src/admin/payment_writes.rs,
# order_transfers.rs). Named zzzzzzz- to record after every other file (one reset for all): it
# captures the fixture's payment (ORDER's, authorized) in two parts, adds a collection to ORDER,
# and sends what those routes leave to Medusa (a refund, errors). The fixture's collection is a
# cart's and authorized: sessions, mark-as-paid and delete on it are refusals Medusa answers. A
# collection created here has an id no later input can name, and a transfer request writes a
# random token: sessions, mark-as-paid and delete of a created collection, and every transfer
# that succeeds (request, cancel, decline) are chained in scenarios/payments-transfers.json.
# The capture answers leave `*captures` out: two captures of one payment come with no ORDER BY.
pw = "/admin/payments/${PAYMENT}"
pcw = "/admin/payment-collections"
V["COLLECTION"] = first("payment_collection")
V["GUEST"] = first("customer", "email = 'shopper@example.com'")
write("zzzzzzz-payments-transfers.jsonl", [
    ("capture no token", "POST", pw + "/capture", {}, {"amount": 5}),
    ("capture unknown payment", "POST", "/admin/payments/pay_missing/capture", ORDERS_ADMIN, {}),
    ("capture zero", "POST", pw + "/capture", ORDERS_ADMIN, {"amount": 0}),
    ("capture a string", "POST", pw + "/capture", ORDERS_ADMIN, {"amount": "5"}),
    ("capture an unknown key", "POST", pw + "/capture", ORDERS_ADMIN, {"amount": 5, "note": "x"}),
    ("capture a part", "POST", pw + "/capture", ORDERS_ADMIN, {"amount": 15}),
    ("capture too much", "POST", pw + "/capture", ORDERS_ADMIN, {"amount": 100}),
    ("capture the whole amount after a part", "POST", pw + "/capture", ORDERS_ADMIN, {}),
    ("capture the rest, fields", "POST", pw + "/capture?fields=id,amount,captured_at", ORDERS_ADMIN,
     {"amount": 35}),
    ("capture a captured payment", "POST", pw + "/capture", ORDERS_ADMIN, {}),
    ("capture with an unknown query", "POST", pw + "/capture?limit=1", ORDERS_ADMIN, {}),
    ("order after the captures", "GET", ao + "?fields=id,summary,payment_status", ORDERS_ADMIN, None),
    ("refund a part", "POST", pw + "/refund", ORDERS_ADMIN, {"amount": 5, "note": "scratched"}),
    ("create collection", "POST", pcw, ORDERS_ADMIN, {"order_id": "${ORDER}", "amount": 12}),
    ("create collection fields", "POST", pcw + "?fields=id,amount,status,currency_code", ORDERS_ADMIN,
     {"order_id": "${ORDER}", "amount": 7.5}),
    ("create collection missing order", "POST", pcw, ORDERS_ADMIN, {"order_id": "order_missing", "amount": 3}),
    ("create collection unknown key", "POST", pcw, ORDERS_ADMIN,
     {"order_id": "${ORDER}", "amount": 3, "currency_code": "eur"}),
    ("create collection no amount", "POST", pcw, ORDERS_ADMIN, {"order_id": "${ORDER}"}),
    ("create collection no token", "POST", pcw, {}, {"order_id": "${ORDER}", "amount": 3}),
    ("session on a cart collection", "POST", pcw + "/${COLLECTION}/payment-sessions", ORDERS_ADMIN,
     {"provider_id": "pp_system_default"}),
    ("session other provider", "POST", pcw + "/${COLLECTION}/payment-sessions", ORDERS_ADMIN,
     {"provider_id": "pp_stripe_stripe"}),
    ("mark a cart collection as paid", "POST", pcw + "/${COLLECTION}/mark-as-paid", ORDERS_ADMIN,
     {"order_id": "${ORDER}"}),
    ("mark as paid without order", "POST", pcw + "/${COLLECTION}/mark-as-paid", ORDERS_ADMIN, {}),
    ("delete an authorized collection", "DELETE", pcw + "/${COLLECTION}", ORDERS_ADMIN, None),
    ("delete a missing collection", "DELETE", pcw + "/pay_col_missing", ORDERS_ADMIN, None),
    ("authorize a missing session", "POST", ao + "/payment-sessions/authorize", ORDERS_ADMIN,
     {"payment_session_id": "payses_missing"}),
    ("credit line without pending difference", "POST", ao + "/credit-lines", ORDERS_ADMIN,
     {"amount": 5, "reference": "manual", "reference_id": "note-1"}),
    ("transfer to a guest", "POST", ao + "/transfer", ORDERS_ADMIN, {"customer_id": "${GUEST}"}),
    ("transfer to a missing customer", "POST", ao + "/transfer", ORDERS_ADMIN, {"customer_id": "cus_missing"}),
    ("transfer without customer", "POST", ao + "/transfer", ORDERS_ADMIN, {"description": "x"}),
    ("transfer missing order", "POST", "/admin/orders/order_missing/transfer", ORDERS_ADMIN,
     {"customer_id": "${CUSTOMER}"}),
    ("transfer with version", "POST", ao + "/transfer?version=1", ORDERS_ADMIN, {"customer_id": "${GUEST}"}),
    ("admin cancel without request", "POST", ao + "/transfer/cancel", ORDERS_ADMIN, None),
    ("store request no token", "POST", o + "/transfer/request", KEY, {}),
    ("store request missing order", "POST", "/store/orders/order_missing/transfer/request", AUTH, {}),
    ("store cancel without request", "POST", o + "/transfer/cancel", AUTH, None),
    ("store decline without request", "POST", o + "/transfer/decline", KEY, {"token": "nope"}),
    ("store decline empty token", "POST", o + "/transfer/decline", KEY, {"token": ""}),
    ("store accept without request", "POST", o + "/transfer/accept", KEY, {"token": "nope"}),
])

# Draft orders (rust/app/src/admin/draft_orders.rs): drafts created through Medusa (createOrderWorkflow,
# forwarded), then the list answered in Rust and what the routes leave to Medusa. Named zzzzzzz- to
# record after every other file; no other file creates a draft, so the list holds only these. Each
# draft has at most one item: several items made in one millisecond have ULIDs in no stable order,
# and Medusa reads them with no ORDER BY. A draft's id is made during the run and no input can name
# it: reading one draft and deleting it are chained in scenarios/draft-orders.json. Here the fixture
# order (not a draft) and missing ids show the errors Medusa keeps.
ado = "/admin/draft-orders"
do_address = {"first_name": "Ana", "last_name": "Paz", "address_1": "Hauptstr. 1", "city": "Berlin",
              "country_code": "de", "postal_code": "10115"}
write("zzzzzzz-draft-orders.jsonl", [
    ("list no drafts", "GET", ado, ADMIN, None),
    ("create draft", "POST", ado, ADMIN,
     {"region_id": "${REGION}", "email": "zz-do-1@example.com", "items": [{"variant_id": "${VARIANT}", "quantity": 2}],
      "shipping_address": do_address, "billing_address": do_address, "metadata": {"src": "cases", "n": 1.0}}),
    ("create empty draft", "POST", ado + "?fields=id,status,is_draft_order", ADMIN,
     {"region_id": "${REGION}", "email": "zz-do-2@example.com"}),
    ("create draft fixture customer", "POST", ado + "?fields=id,email,customer_id", ADMIN,
     {"region_id": "${REGION}", "customer_id": "${CUSTOMER}",
      "items": [{"variant_id": "${VARIANT_WRAP}", "quantity": 1, "unit_price": 4.25}]}),
    ("list default", "GET", ado, ADMIN, None),
    ("list fields", "GET", ado + "?fields=id,email,display_id,total,subtotal,summary,metadata,payment_status", ADMIN,
     None),
    ("list page", "GET", ado + "?limit=1&offset=1", ADMIN, None),
    ("list past the end", "GET", ado + "?offset=10", ADMIN, None),
    ("list items without totals", "GET", ado + "?fields=id,*items", ADMIN, None),
    ("list search", "GET", ado + "?q=zz-do-1", ADMIN, None),
    ("list region filter", "GET", ado + "?region_id=${REGION}", ADMIN, None),
    ("list ordered", "GET", ado + "?order=-created_at", ADMIN, None),
    ("list no token", "GET", ado, {}, None),
    ("list customer token", "GET", ado, {"authorization": f"Bearer {V['TOKEN']}"}, None),
    ("order not a draft", "GET", ado + "/${ORDER}", ADMIN, None),
    ("draft missing", "GET", ado + "/order_missing", ADMIN, None),
    ("draft version", "GET", ado + "/${ORDER}?version=1", ADMIN, None),
    ("delete order not a draft", "DELETE", ado + "/${ORDER}", ADMIN, None),
    ("delete missing", "DELETE", ado + "/order_missing", ADMIN, None),
    ("delete missing query", "DELETE", ado + "/order_missing?x=1", ADMIN, None),
    ("delete no token", "DELETE", ado + "/order_missing", {}, None),
    ("update missing", "POST", ado + "/order_missing", ADMIN, {"email": "zz-do-x@example.com"}),
    ("convert missing", "POST", ado + "/order_missing/convert-to-order", ADMIN, None),
    ("list at the end", "GET", ado + "?fields=id,email,total", ADMIN, None),
])

# Small admin writes (rust/app/src/admin/reason_writes.rs, admin_catalog/category_writes.rs):
# return and refund reasons, product categories, and the batches of products in a category or a
# collection. Named zzzzzzz- to record after every other file (one reset for all). Rows created
# here have ids no later input can name, so updating and deleting a created reason or category, a
# child category, reranking, and the batches are chained in scenarios/admin-small-writes.json.
# Here: creations, the fixture's refund reasons (updated, one deleted) and its Internal category
# (updated), and what Rust leaves to Medusa. One row per request: rows created in one millisecond
# get ULIDs in no stable order.
V.update({
    "REFR_SHIPPING": first("refund_reason", "code = 'shipping_issue'"),
    "REFR_CARE": first("refund_reason", "code = 'customer_care_adjustment'"),
    "REFR_PRICING": first("refund_reason", "code = 'pricing_error'"),
    "PCAT_APPAREL": first("product_category", "handle = 'apparel'"),
    "PCAT_LONG": first("product_category", "handle = 'long-sleeves'"),
    "PCAT_INTERNAL": first("product_category", "handle = 'internal'"),
    "PCAT_HIDDEN": first("product_category", "handle = 'hidden'"),
})
rr = "/admin/return-reasons"
rf = "/admin/refund-reasons"
pc = "/admin/product-categories"
write("zzzzzzz-admin-small-writes.jsonl", [
    # Return reasons
    ("return reason create", "POST", rr, ADMIN, {"value": "too_big", "label": "Too big"}),
    ("return reason create description fields", "POST", rr + "?fields=id,value,label,description", ADMIN,
     {"value": "too_small", "label": "Too small", "description": "Smaller than expected"}),
    ("return reason create null description metadata", "POST", rr, ADMIN,
     {"value": "damaged", "label": "Damaged", "description": None, "metadata": {"source": "admin", "n": 1}}),
    ("return reason create no label", "POST", rr, ADMIN, {"value": "x"}),
    ("return reason create unknown key", "POST", rr, ADMIN, {"value": "x", "label": "X", "foo": 1}),
    ("return reason create parent missing", "POST", rr, ADMIN,
     {"value": "x", "label": "X", "parent_return_reason_id": "rr_missing"}),
    ("return reason create no token", "POST", rr, {}, {"value": "x", "label": "X"}),
    ("return reason update missing", "POST", rr + "/rr_missing", ADMIN, {"value": "y", "label": "Y"}),
    ("return reason delete missing", "DELETE", rr + "/rr_missing", ADMIN, None),
    ("return reasons after", "GET", rr + "?fields=id,value,label,description,metadata", ADMIN, None),
    # Refund reasons
    ("refund reason create", "POST", rf, ADMIN, {"label": "Late delivery", "code": "late_delivery"}),
    ("refund reason create null description fields", "POST", rf + "?fields=id,code,description", ADMIN,
     {"label": "Goodwill", "code": "goodwill", "description": None}),
    ("refund reason create no code", "POST", rf, ADMIN, {"label": "X"}),
    ("refund reason create unknown key", "POST", rf, ADMIN, {"label": "X", "code": "x", "metadata": {}}),
    ("refund reason update label", "POST", rf + "/${REFR_SHIPPING}", ADMIN, {"label": "Shipping problem"}),
    ("refund reason update description fields", "POST", rf + "/${REFR_CARE}?fields=id,code,description",
     ADMIN, {"description": "Kept the customer happy", "code": "care"}),
    ("refund reason update same label", "POST", rf + "/${REFR_SHIPPING}", ADMIN, {"label": "Shipping problem"}),
    ("refund reason update missing", "POST", rf + "/refr_missing", ADMIN, {"label": "Y"}),
    ("refund reason update unknown key", "POST", rf + "/${REFR_CARE}", ADMIN, {"foo": "y"}),
    ("refund reason delete", "DELETE", rf + "/${REFR_PRICING}", ADMIN, None),
    ("refund reason delete missing", "DELETE", rf + "/refr_missing", ADMIN, None),
    ("refund reason delete no token", "DELETE", rf + "/${REFR_CARE}", {}, None),
    ("refund reasons after", "GET", rf + "?fields=id,code,label,description", ADMIN, None),
    # Product categories
    ("category create root", "POST", pc, ADMIN, {"name": "Lab Shoes"}),
    ("category create child fields", "POST", pc + "?fields=id,name,handle,rank,mpath,parent_category_id,"
     "is_active,description", ADMIN,
     {"name": "Lab Socks", "handle": "lab-socks", "description": "Warm", "is_active": True,
      "parent_category_id": "${PCAT_APPAREL}"}),
    ("category create rank past the end", "POST", pc + "?fields=id,rank,mpath,*parent_category", ADMIN,
     {"name": "Lab Cuffs", "rank": 5, "parent_category_id": "${PCAT_LONG}", "is_internal": True,
      "external_id": "ext-1", "metadata": {"a": 1}}),
    ("category create rank first", "POST", pc, ADMIN,
     {"name": "Lab First", "rank": 0, "parent_category_id": "${PCAT_APPAREL}"}),
    ("category create handle taken", "POST", pc, ADMIN, {"name": "Shirts again", "handle": "shirts"}),
    ("category create parent missing", "POST", pc, ADMIN, {"name": "Orphan", "parent_category_id": "pcat_missing"}),
    ("category create unicode name", "POST", pc, ADMIN, {"name": "Café"}),
    ("category create additional data", "POST", pc, ADMIN, {"name": "Extra", "additional_data": {"a": 1}}),
    ("category create no name", "POST", pc, ADMIN, {"handle": "no-name"}),
    ("category create no token", "POST", pc, {}, {"name": "X"}),
    ("category update", "POST", pc + "/${PCAT_INTERNAL}", ADMIN,
     {"description": "Staff only", "metadata": {"team": "ops"}, "external_id": "int-1"}),
    ("category update same values", "POST", pc + "/${PCAT_INTERNAL}?fields=id,description", ADMIN,
     {"description": "Staff only"}),
    ("category update rank", "POST", pc + "/${PCAT_INTERNAL}", ADMIN, {"rank": 0}),
    ("category update parent", "POST", pc + "/${PCAT_HIDDEN}", ADMIN, {"parent_category_id": "${PCAT_APPAREL}"}),
    ("category update handle taken", "POST", pc + "/${PCAT_INTERNAL}", ADMIN, {"handle": "shirts"}),
    ("category update missing", "POST", pc + "/pcat_missing", ADMIN, {"name": "Y"}),
    ("category delete with children", "DELETE", pc + "/${PCAT_APPAREL}", ADMIN, None),
    ("category delete missing", "DELETE", pc + "/pcat_missing", ADMIN, None),
    ("category products missing", "POST", pc + "/pcat_missing/products", ADMIN, {"add": ["prod_missing"]}),
    ("categories after", "GET", pc + "?fields=id,name,handle,rank,mpath,parent_category_id,description,"
     "external_id,metadata&limit=50", ADMIN, None),
    # Batches
    ("collection products missing", "POST", "/admin/collections/pcol_missing/products", ADMIN,
     {"add": ["prod_missing"]}),
])

# Admin product options, adding and deleting variants (rust/app/src/admin_catalog/
# product_options.rs, variant_writes.rs). Named zzzzzzz- to record after every other file (one reset
# for all), so no other case sees its rows. The reads go to the fixture's options; the writes
# answered in Rust here create options of their own with at most one value (rows of one table made
# in one millisecond get ULIDs in no stable order); updates, deletes and variants on rows made
# during the run are chained in scenarios/admin-product-options.json, and here go to ids that do
# not exist or to rows of the fixture Medusa refuses to change.
PO_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
PO_PROD = sql("select id from product where handle = 'gift-wrap'")
PO_OPT = sql(f"select product_option_id from product_product_option where product_id = '{PO_PROD}' "
             "order by product_option_id limit 1")
PO_VAL = sql(f"select id from product_option_value where option_id = '{PO_OPT}' order by id limit 1")
PO_OTHER = sql(f"select id from product_option where id <> '{PO_OPT}' order by id limit 1")
PO_SHORTS = sql("select id from product where handle = 'shorts'")
PO_VARIANT = sql(f"select id from product_variant where product_id = '{PO_SHORTS}' order by id limit 1")
po = "/admin/product-options"
write("zzzzzzz-admin-product-options.jsonl", [
    ("options list", "GET", po, PO_ADMIN, None),
    ("options list page", "GET", po + "?limit=2&offset=3", PO_ADMIN, None),
    ("options list fields", "GET", po + "?fields=id,title,values.value,products.handle", PO_ADMIN, None),
    ("options list star values", "GET", po + "?fields=id,*values", PO_ADMIN, None),
    ("options list plus field", "GET", po + "?fields=%2Bdeleted_at", PO_ADMIN, None),
    ("options list filter", "GET", po + "?title=Size", PO_ADMIN, None),
    ("options list q", "GET", po + "?q=Size", PO_ADMIN, None),
    ("options list order", "GET", po + "?order=title", PO_ADMIN, None),
    ("options list deep relation", "GET", po + "?fields=id,*products.variants", PO_ADMIN, None),
    ("options list root star", "GET", po + "?fields=*", PO_ADMIN, None),
    ("options list no token", "GET", po, {}, None),
    ("options list customer token", "GET", po, {"authorization": AUTH["authorization"]}, None),
    ("option one", "GET", f"{po}/{PO_OPT}", PO_ADMIN, None),
    ("option one fields", "GET", f"{po}/{PO_OPT}?fields=id,title,*products", PO_ADMIN, None),
    ("option missing", "GET", f"{po}/opt_missing", PO_ADMIN, None),
    ("option values", "GET", f"{po}/{PO_OPT}/values", PO_ADMIN, None),
    ("option values page fields", "GET", f"{po}/{PO_OPT}/values?limit=1&offset=1&fields=id,value,*option",
     PO_ADMIN, None),
    ("option values filter", "GET", f"{po}/{PO_OPT}/values?value=White", PO_ADMIN, None),
    ("option values missing option", "GET", f"{po}/opt_missing/values", PO_ADMIN, None),
    ("option value one", "GET", f"{po}/{PO_OPT}/values/{PO_VAL}", PO_ADMIN, None),
    ("option value one fields", "GET", f"{po}/{PO_OPT}/values/{PO_VAL}?fields=value,*option", PO_ADMIN, None),
    ("option value missing", "GET", f"{po}/{PO_OPT}/values/optval_missing", PO_ADMIN, None),
    ("option value of another option", "GET", f"{po}/{PO_OTHER}/values/{PO_VAL}", PO_ADMIN, None),
    ("product options", "GET", f"/admin/products/{PO_PROD}/options", PO_ADMIN, None),
    ("product options fields", "GET", f"/admin/products/{PO_PROD}/options?fields=id,*values,products.id",
     PO_ADMIN, None),
    ("product options missing product", "GET", "/admin/products/prod_missing/options", PO_ADMIN, None),
    ("product options filter", "GET", f"/admin/products/{PO_PROD}/options?title=Paper", PO_ADMIN, None),
    ("option create", "POST", po, PO_ADMIN, {"title": "Case Material", "values": ["Wood"]}),
    ("option create exclusive ranked fields", "POST", po + "?fields=id,title,is_exclusive,*values", PO_ADMIN,
     {"title": "Case Finish", "values": ["Matte"], "ranks": {"Matte": 3}, "is_exclusive": True}),
    ("option create no values", "POST", po + "?fields=id,title,values.id", PO_ADMIN,
     {"title": "Case Empty", "values": []}),
    ("option create title taken", "POST", po, PO_ADMIN, {"title": "Case Material", "values": ["Steel"]}),
    ("option create rank of unknown value", "POST", po, PO_ADMIN,
     {"title": "Case Ranked", "values": ["A"], "ranks": {"B": 1}}),
    ("option create metadata", "POST", po, PO_ADMIN, {"title": "Case Meta", "values": ["A"], "metadata": {"a": 1}}),
    ("option create no title", "POST", po, PO_ADMIN, {"values": ["A"]}),
    ("option create no token", "POST", po, {}, {"title": "Case Anonymous", "values": ["A"]}),
    ("option update missing", "POST", f"{po}/opt_missing", PO_ADMIN, {"title": "x"}),
    ("option delete missing", "DELETE", f"{po}/opt_missing", PO_ADMIN, None),
    ("option delete used", "DELETE", f"{po}/{PO_OPT}", PO_ADMIN, None),
    ("value update missing", "POST", f"{po}/{PO_OPT}/values/optval_missing", PO_ADMIN, {"value": "x"}),
    ("value delete used", "DELETE", f"{po}/{PO_OPT}/values/{PO_VAL}", PO_ADMIN, None),
    ("value delete missing", "DELETE", f"{po}/{PO_OPT}/values/optval_missing", PO_ADMIN, None),
    ("variant add missing product", "POST", "/admin/products/prod_missing/variants?fields=id", PO_ADMIN,
     {"title": "X", "options": {"Size": "S"}, "prices": [{"currency_code": "eur", "amount": 1}]}),
    ("variant add existing combination", "POST", f"/admin/products/{PO_SHORTS}/variants?fields=id", PO_ADMIN,
     {"title": "Again", "options": {"Size": "S"}, "prices": [{"currency_code": "eur", "amount": 1}]}),
    ("variant delete missing", "DELETE", "/admin/products/prod_missing/variants/variant_missing", PO_ADMIN, None),
    ("variant delete other product", "DELETE", f"/admin/products/{PO_PROD}/variants/{PO_VARIANT}", PO_ADMIN, None),
    ("variant link item missing variant", "POST",
     f"/admin/products/{PO_SHORTS}/variants/variant_missing/inventory-items?fields=id", PO_ADMIN,
     {"inventory_item_id": "iitem_missing", "required_quantity": 1}),
    ("variant link item bad quantity", "POST",
     f"/admin/products/{PO_SHORTS}/variants/{PO_VARIANT}/inventory-items?fields=id", PO_ADMIN,
     {"inventory_item_id": "iitem_missing", "required_quantity": "x"}),
    ("options list after", "GET", po + "?limit=50&fields=id,title,is_exclusive,values.value", PO_ADMIN, None),
])

# Stock locations, fulfillment sets, service zones, shipping options and reservations
# (rust/app/src/admin_inventory/{location_writes,reservation_writes}.rs,
# admin/{fulfillment_set_writes,shipping_option_writes}.rs). Named zzzzzzz- to record after every
# other file. The writes that create rows chain on ids made during the run, which no input can
# name: scenarios/stock-fulfillment.json covers them. Here only what leaves the fixture as it was
# (refusals, unknown ids, updates that change nothing, which still publish their workflow
# events) and the requests left to Medusa that Medusa refuses, so no later case sees a change.
# Medusa writes on several requests this port leaves to it (a link to an unknown channel, a
# location deleted with its sets): those are left out here. The fixture's location stocks
# 1000000 of each item, so "too much" is more than that.
V.update({
    "SHIPPING_OPTION": first("shipping_option"),
    "SO_RULE": first("shipping_option_rule"),
    "RES_QTY": sql(f"select quantity::int from reservation_item where id = '{V['RESERVATION']}'"),
    "LOCATION_NAME": sql(f"select name from stock_location where id = '{V['STOCK_LOCATION']}'"),
    "SET_NAME": sql(f"select name from fulfillment_set where id = '{V['FULFILLMENT_SET']}'"),
    "ZONE_NAME": sql(f"select name from service_zone where id = '{V['SERVICE_ZONE']}'"),
    "SO_NAME": sql("select name from shipping_option where deleted_at is null order by id limit 1"),
    "SO_TYPE": first("shipping_option_type"),
    "PROFILE": first("shipping_profile"),
})
SF = {"authorization": "Bearer " + jwt(admin_claims)}
sl = "/admin/stock-locations/${STOCK_LOCATION}"
fs = "/admin/fulfillment-sets/${FULFILLMENT_SET}"
new_option = {"name": "ZZ courier", "service_zone_id": "${SERVICE_ZONE}", "shipping_profile_id": "${PROFILE}",
              "provider_id": "manual_manual", "price_type": "flat", "type_id": "${SO_TYPE}",
              "prices": [{"currency_code": "eur", "amount": 5}]}
shirt_levels = "/admin/inventory-items/${INV_SHIRT}/location-levels"
write("zzzzzzz-stock-fulfillment.jsonl", [
    ("provider options", "GET", "/admin/fulfillment-providers/manual_manual/options", SF, None),
    ("provider options query", "GET", "/admin/fulfillment-providers/manual_manual/options?limit=1", SF, None),
    ("provider options unknown", "GET", "/admin/fulfillment-providers/fp_missing/options", SF, None),
    ("provider options no token", "GET", "/admin/fulfillment-providers/manual_manual/options", {}, None),
    ("item levels", "GET", shirt_levels, SF, None),
    ("item levels page", "GET", shirt_levels + "?limit=1&offset=0", SF, None),
    ("item levels past the end", "GET", shirt_levels + "?offset=5", SF, None),
    ("item levels fields", "GET", shirt_levels + "?fields=id,location_id", SF, None),
    ("item levels filter", "GET", shirt_levels + "?location_id=${STOCK_LOCATION}", SF, None),
    ("item levels unknown item", "GET", "/admin/inventory-items/iitem_missing/location-levels", SF, None),
    ("item levels no token", "GET", shirt_levels, {}, None),
    ("update location same name", "POST", sl + "?fields=id,name", SF, {"name": "${LOCATION_NAME}"}),
    ("update location no name", "POST", sl + "?fields=id,name", SF, {"metadata": None}),
    ("update location address id", "POST", sl, SF, {"name": "${LOCATION_NAME}", "address_id": None}),
    ("update location unknown key", "POST", sl, SF, {"name": "${LOCATION_NAME}", "x": 1}),
    ("update location fields left to medusa", "POST", sl + "?fields=id,*fulfillment_sets", SF,
     {"name": "${LOCATION_NAME}"}),
    ("update unknown location", "POST", "/admin/stock-locations/sloc_missing", SF, {"name": "x"}),
    ("update location no token", "POST", sl, {}, {"name": "x"}),
    ("delete unknown location", "DELETE", "/admin/stock-locations/sloc_missing", SF, None),
    ("delete location query", "DELETE", "/admin/stock-locations/sloc_missing?x=1", SF, None),
    ("link channels unknown key", "POST", sl + "/sales-channels", SF, {"add": [], "x": 1}),
    ("unlink channel not linked", "POST", sl + "/sales-channels?fields=id", SF, {"remove": ["sc_missing"]}),
    ("set name taken", "POST", sl + "/fulfillment-sets", SF, {"name": "${SET_NAME}", "type": "shipping"}),
    ("set unknown key", "POST", sl + "/fulfillment-sets", SF, {"name": "ZZ set", "type": "shipping", "x": 1}),
    ("delete unknown set", "DELETE", "/admin/fulfillment-sets/fuset_missing", SF, None),
    ("delete set no token", "DELETE", "/admin/fulfillment-sets/fuset_missing", {}, None),
    ("zone same name", "POST", fs + "/service-zones/${SERVICE_ZONE}?fields=id,service_zones.name", SF,
     {"name": "${ZONE_NAME}"}),
    ("zone same name defaults", "POST", fs + "/service-zones/${SERVICE_ZONE}", SF, {"name": "${ZONE_NAME}"}),
    ("zone not on the set", "POST", fs + "/service-zones/serzo_missing", SF, {"name": "x"}),
    ("zone unknown set", "POST", "/admin/fulfillment-sets/fuset_missing/service-zones/${SERVICE_ZONE}", SF,
     {"name": "x"}),
    ("delete zone not on the set", "DELETE", fs + "/service-zones/serzo_missing", SF, None),
    ("create zone name taken", "POST", fs + "/service-zones", SF, {"name": "${ZONE_NAME}"}),
    ("create zone unknown key", "POST", fs + "/service-zones", SF, {"name": "ZZ zone", "x": 1}),
    ("create zone bad geo zone", "POST", fs + "/service-zones", SF,
     {"name": "ZZ zone", "geo_zones": [{"type": "city", "country_code": "pe", "province_code": "x"}]}),
    ("create zone empty country", "POST", fs + "/service-zones", SF,
     {"name": "ZZ zone", "geo_zones": [{"type": "country", "country_code": ""}]}),
    ("create zone unknown set", "POST", "/admin/fulfillment-sets/fuset_missing/service-zones", SF,
     {"name": "ZZ zone"}),
    ("create option calculated", "POST", "/admin/shipping-options", SF, {**new_option, "price_type": "calculated"}),
    ("create option type and type id", "POST", "/admin/shipping-options", SF,
     {**new_option, "type": {"label": "x", "code": "x"}}),
    ("create option unknown zone", "POST", "/admin/shipping-options", SF,
     {**new_option, "service_zone_id": "serzo_missing"}),
    ("create option unknown provider", "POST", "/admin/shipping-options", SF,
     {**new_option, "provider_id": "fp_missing"}),
    ("create option unknown key", "POST", "/admin/shipping-options", SF, {**new_option, "x": 1}),
    ("create option no token", "POST", "/admin/shipping-options", {}, new_option),
    ("update option same name", "POST", "/admin/shipping-options/${SHIPPING_OPTION}?fields=id,name", SF,
     {"name": "${SO_NAME}"}),
    ("update option prices", "POST", "/admin/shipping-options/${SHIPPING_OPTION}", SF,
     {"prices": [{"region_id": "reg_missing", "amount": 1}]}),
    ("update option null metadata", "POST", "/admin/shipping-options/${SHIPPING_OPTION}", SF, {"metadata": None}),
    ("update unknown option", "POST", "/admin/shipping-options/so_missing", SF, {"name": "x"}),
    ("delete unknown option", "DELETE", "/admin/shipping-options/so_missing", SF, None),
    ("rules unknown rule", "POST", "/admin/shipping-options/${SHIPPING_OPTION}/rules/batch", SF,
     {"delete": ["sorul_missing"]}),
    ("rules update", "POST", "/admin/shipping-options/${SHIPPING_OPTION}/rules/batch", SF,
     {"update": [{"id": "sorul_missing", "attribute": "is_return", "operator": "eq", "value": "false"}]}),
    ("rules bad value", "POST", "/admin/shipping-options/${SHIPPING_OPTION}/rules/batch", SF,
     {"create": [{"attribute": "x", "operator": "in", "value": "a"}]}),
    ("rules unknown option", "POST", "/admin/shipping-options/so_missing/rules/batch", SF,
     {"create": [{"attribute": "x", "operator": "eq", "value": "a"}]}),
    ("reserve too much", "POST", "/admin/reservations", SF,
     {"inventory_item_id": "${INV_SHIRT}", "location_id": "${STOCK_LOCATION}", "quantity": 1000001}),
    ("reserve not stocked", "POST", "/admin/reservations", SF,
     {"inventory_item_id": "${INV_SHIRT}", "location_id": "sloc_missing", "quantity": 1}),
    ("reserve unknown item", "POST", "/admin/reservations", SF,
     {"inventory_item_id": "iitem_missing", "location_id": "${STOCK_LOCATION}", "quantity": 1}),
    ("reserve decimal", "POST", "/admin/reservations", SF,
     {"inventory_item_id": "${INV_SHIRT}", "location_id": "sloc_missing", "quantity": 1.5}),
    ("reserve backorder", "POST", "/admin/reservations", SF,
     {"inventory_item_id": "${INV_SHIRT}", "location_id": "${STOCK_LOCATION}", "quantity": 1,
      "allow_backorder": True}),
    ("reserve no token", "POST", "/admin/reservations", {},
     {"inventory_item_id": "${INV_SHIRT}", "location_id": "${STOCK_LOCATION}", "quantity": 1}),
    ("update reservation same quantity", "POST", "/admin/reservations/${RESERVATION}?fields=id,quantity", SF,
     {"quantity": int(V["RES_QTY"])}),
    ("update reservation too much", "POST", "/admin/reservations/${RESERVATION}", SF, {"quantity": 2000000}),
    ("update reservation not stocked", "POST", "/admin/reservations/${RESERVATION}", SF,
     {"location_id": "sloc_missing"}),
    ("update unknown reservation", "POST", "/admin/reservations/resitem_missing", SF, {"quantity": 1}),
    ("update reservation unknown key", "POST", "/admin/reservations/${RESERVATION}", SF, {"x": 1}),
    ("delete unknown reservation", "DELETE", "/admin/reservations/resitem_missing", SF, None),
])

# The rest of auth and the admin user routes (rust/app/src/auth_routes.rs, auth_reset.rs,
# auth_verification.rs, admin/user_writes.rs): the `/auth/:actor_type/:auth_provider` routes for
# other actors and providers, the provider list, the OAuth start and callback of emailpass, the
# provider's 401s for bodies without credentials, creating a user from an auth identity (the
# cases that end before a user is written), verifications, the MFA factor list, and the admin
# user's providers, password reset and own update. Named zzzzzzz- to record after every other
# file; its writes are its own rows (verifications of the fixture identities, reset tokens of
# the admin) and the admin user's names and metadata (the names set back to null at the end).
user_token = lambda **kw: {"authorization": "Bearer " + jwt({**admin_claims, **kw})}
CUSTOMER_AUTH = {"authorization": f"Bearer {V['TOKEN']}"}
creds = lambda **kw: kw
au = "/admin/users/${USER}"
write("zzzzzzz-auth-users.jsonl", [
    ("providers customer", "GET", "/auth/customer/providers", {}, None),
    ("providers user", "GET", "/auth/user/providers", {}, None),
    ("providers other actor", "GET", "/auth/vendor/providers", ADMIN, None),
    ("providers query", "GET", "/auth/customer/providers?x=1", {}, None),
    ("login start customer", "GET", "/auth/customer/emailpass", {}, None),
    ("login start user", "GET", "/auth/user/emailpass", {}, None),
    ("login start query", "GET", "/auth/customer/emailpass?email=ana@example.com&password=x", {}, None),
    ("login start other provider", "GET", "/auth/customer/oauthx", {}, None),
    ("login other provider", "POST", "/auth/customer/oauthx", {}, creds(email="a@b.c", password="x")),
    ("login other actor", "POST", "/auth/vendor/emailpass", {}, creds(email="nobody@example.com", password="x")),
    ("login no password", "POST", "/auth/customer/emailpass", {}, creds(email="ana@example.com")),
    ("login password number", "POST", "/auth/user/emailpass", {}, creds(email="admin@example.com", password=5)),
    ("login no email", "POST", "/auth/customer/emailpass", {}, creds(password="x")),
    ("login empty email", "POST", "/auth/user/emailpass", {}, creds(email="", password="x")),
    ("login empty body", "POST", "/auth/customer/emailpass", {}, {}),
    ("login extra key no password", "POST", "/auth/customer/emailpass", {}, creds(email="a@b.c", remember=True)),
    ("register no email", "POST", "/auth/user/emailpass/register", {}, creds(password="x")),
    ("register other provider", "POST", "/auth/customer/oauthx/register", {}, creds(email="a@b.c", password="x")),
    ("reset other actor", "POST", "/auth/vendor/emailpass/reset-password", {}, {"identifier": "nobody@example.com"}),
    ("callback get customer", "GET", "/auth/customer/emailpass/callback", {}, None),
    ("callback post user", "POST", "/auth/user/emailpass/callback", {}, admin_login),
    ("callback post empty", "POST", "/auth/customer/emailpass/callback", {}, {}),
    ("callback query", "GET", "/auth/customer/emailpass/callback?code=x", {}, None),
    ("callback other provider", "GET", "/auth/user/oauthx/callback", {}, None),
    ("create user no token", "POST", "/auth/emailpass/user", {}, {}),
    ("create user registered", "POST", "/auth/emailpass/user", ADMIN, {}),
    ("create user no email", "POST", "/auth/emailpass/user", user_token(actor_id="", app_metadata={}), None),
    ("create user customer token", "POST", "/auth/emailpass/user", CUSTOMER_AUTH, {}),
    ("create user mfa", "POST", "/auth/emailpass/user", user_token(actor_id="", mfa_enabled=True), {}),
    ("create user no identity", "POST", "/auth/emailpass/user",
     user_token(actor_id="", auth_identity_id=""), {}),
    ("create user other provider", "POST", "/auth/oauthx/user", user_token(actor_id=""), {}),
    ("create user other provider no token", "POST", "/auth/oauthx/user", {}, {}),
    ("create user actor as provider", "POST", "/auth/customer/user", user_token(actor_id=""), {}),
    ("create user user provider", "POST", "/auth/user/user", {}, {}),
    ("verification request no token", "POST", "/auth/verification/request", {},
     {"entity_id": "ana@example.com", "entity_type": "email"}),
    ("verification request", "POST", "/auth/verification/request", CUSTOMER_AUTH,
     {"entity_id": "ana@example.com", "entity_type": "email"}),
    ("verification request again", "POST", "/auth/verification/request", CUSTOMER_AUTH,
     {"entity_id": "ana@example.com", "entity_type": "email"}),
    ("verification request metadata", "POST", "/auth/verification/request", ADMIN,
     {"entity_id": "+51 900 000 000", "entity_type": "phone", "code_provider": "token",
      "metadata": {"channel": "sms", "n": 2.0}}),
    ("verification request actorless", "POST", "/auth/verification/request",
     actorless(identity), {"entity_id": "ana2@example.com", "entity_type": "email"}),
    ("verification request other provider", "POST", "/auth/verification/request", CUSTOMER_AUTH,
     {"entity_id": "ana@example.com", "entity_type": "email", "code_provider": "sms"}),
    ("verification request unknown identity", "POST", "/auth/verification/request",
     actorless("authid_missing"), {"entity_id": "x@example.com", "entity_type": "email"}),
    ("verification request unknown key", "POST", "/auth/verification/request", CUSTOMER_AUTH,
     {"entity_id": "ana@example.com", "entity_type": "email", "x": 1}),
    ("verification confirm unknown code", "POST", "/auth/verification/confirm", {}, {"code": "nope"}),
    ("verification confirm with token", "POST", "/auth/verification/confirm", CUSTOMER_AUTH,
     {"code": "nope", "code_provider": "token"}),
    ("verification confirm other provider", "POST", "/auth/verification/confirm", {},
     {"code": "nope", "code_provider": "sms"}),
    ("verification confirm no code", "POST", "/auth/verification/confirm", {}, {}),
    ("mfa factors customer", "GET", "/auth/mfa/factors", CUSTOMER_AUTH, None),
    ("mfa factors user", "GET", "/auth/mfa/factors", ADMIN, None),
    ("mfa factors actorless", "GET", "/auth/mfa/factors", actorless(identity), None),
    ("mfa factors no token", "GET", "/auth/mfa/factors", {}, None),
    ("mfa factors mfa pending", "GET", "/auth/mfa/factors", user_token(mfa_enabled=True), None),
    ("mfa factor create no token", "POST", "/auth/mfa/factors", {}, {"provider": "totp"}),
    ("admin auth providers", "GET", au + "/auth-providers", ADMIN, None),
    ("admin auth providers unknown user", "GET", "/admin/users/user_missing/auth-providers", ADMIN, None),
    ("admin auth providers query", "GET", au + "/auth-providers?fields=id", ADMIN, None),
    ("admin auth providers no token", "GET", au + "/auth-providers", {}, None),
    ("admin reset password unknown user", "POST", "/admin/users/user_missing/reset-password", ADMIN, None),
    ("admin reset password", "POST", au + "/reset-password", ADMIN, None),
    ("admin reset password body", "POST", au + "/reset-password", ADMIN, {"x": 1}),
    ("admin reset password customer token", "POST", au + "/reset-password", CUSTOMER_AUTH, None),
    ("admin roles", "GET", au + "/roles", ADMIN, None),
    ("admin update me", "POST", "/admin/users/me", ADMIN, {"first_name": "Ad", "metadata": {"theme": "dark"}}),
    ("admin update me fields", "POST", "/admin/users/me?fields=id,first_name,last_name", ADMIN,
     {"last_name": "Min"}),
    ("admin update me unknown field", "POST", "/admin/users/me", ADMIN, {"email": "x@example.com"}),
    ("admin update me no token", "POST", "/admin/users/me", {}, {"first_name": "X"}),
    ("admin update me back", "POST", "/admin/users/me?fields=id,first_name,last_name", ADMIN,
     {"first_name": None, "last_name": None}),
])

# Admin returns (rust/app/src/admin/returns.rs): the list and retrieve on the fixture, which has no
# return, and the refusals every write route makes before it writes (a missing return, a missing
# order), then what those routes leave to Medusa (bodies the validators refuse, a query string,
# other credentials). Nothing here writes. Returns with items, the order change checks and the
# canceled request are in scenarios/admin-returns.json, on an order made there.
r = "/admin/returns"
rm = r + "/ret_missing"
write("zzzzzzz-admin-returns.jsonl", [
    ("list default", "GET", r, ORDERS_ADMIN, None),
    ("list fields and page", "GET", r + "?fields=id,status,display_id,refund_amount&limit=5&offset=1", ORDERS_ADMIN,
     None),
    ("list items", "GET", r + "?fields=id,*items", ORDERS_ADMIN, None),
    ("list filter", "GET", r + "?status=requested", ORDERS_ADMIN, None),
    ("list star", "GET", r + "?fields=*", ORDERS_ADMIN, None),
    ("list no token", "GET", r, {}, None),
    ("one missing", "GET", rm, ORDERS_ADMIN, None),
    ("one missing fields", "GET", rm + "?fields=id,status", ORDERS_ADMIN, None),
    ("one missing order fields", "GET", rm + "?fields=id,order.id", ORDERS_ADMIN, None),
    ("one no token", "GET", rm, {}, None),
    ("begin missing order", "POST", r, ORDERS_ADMIN, {"order_id": "order_missing", "description": "d",
                                                     "metadata": {"a": 1}, "no_notification": False}),
    ("begin missing order id", "POST", r, ORDERS_ADMIN, {"description": "d"}),
    ("begin unknown key", "POST", r, ORDERS_ADMIN, {"order_id": "order_missing", "items": []}),
    ("begin missing order query", "POST", r + "?fields=id", ORDERS_ADMIN, {"order_id": "order_missing"}),
    ("begin no token", "POST", r, {}, {"order_id": "order_missing"}),
    ("update missing", "POST", rm, ORDERS_ADMIN, {"location_id": "sloc_1", "metadata": None}),
    ("update bad body", "POST", rm, ORDERS_ADMIN, {"status": "received"}),
    ("cancel missing", "POST", rm + "/cancel", ORDERS_ADMIN, {"no_notification": True}),
    ("confirm request missing", "POST", rm + "/request", ORDERS_ADMIN, {}),
    ("cancel request missing", "DELETE", rm + "/request", ORDERS_ADMIN, None),
    ("request items missing", "POST", rm + "/request-items", ORDERS_ADMIN,
     {"items": [{"id": "ordli_1", "quantity": 1, "reason_id": "rr_1", "metadata": {}}]}),
    ("request items bad body", "POST", rm + "/request-items", ORDERS_ADMIN, {"items": [{"id": "ordli_1"}]}),
    ("update request item missing", "POST", rm + "/request-items/act_1", ORDERS_ADMIN,
     {"quantity": 2, "internal_note": None}),
    ("remove request item missing", "DELETE", rm + "/request-items/act_1", ORDERS_ADMIN, None),
    ("receive missing", "POST", rm + "/receive", ORDERS_ADMIN, {"description": "d"}),
    ("cancel receive missing", "DELETE", rm + "/receive", ORDERS_ADMIN, None),
    ("confirm receive missing", "POST", rm + "/receive/confirm", ORDERS_ADMIN, {"no_notification": False}),
    ("receive items missing", "POST", rm + "/receive-items", ORDERS_ADMIN,
     {"items": [{"id": "ordli_1", "quantity": 1}]}),
    ("receive items quantity zero", "POST", rm + "/receive-items", ORDERS_ADMIN,
     {"items": [{"id": "ordli_1", "quantity": 0}]}),
    ("update receive item missing", "POST", rm + "/receive-items/act_1", ORDERS_ADMIN, {"quantity": 1}),
    ("remove receive item missing", "DELETE", rm + "/receive-items/act_1", ORDERS_ADMIN, None),
    ("dismiss items missing", "POST", rm + "/dismiss-items", ORDERS_ADMIN, {"items": []}),
    ("update dismiss item missing", "POST", rm + "/dismiss-items/act_1", ORDERS_ADMIN, {}),
    ("remove dismiss item missing", "DELETE", rm + "/dismiss-items/act_1", ORDERS_ADMIN, None),
    ("shipping missing", "POST", rm + "/shipping-method", ORDERS_ADMIN,
     {"shipping_option_id": "${SO_STANDARD}", "custom_amount": 5}),
    ("shipping bad body", "POST", rm + "/shipping-method", ORDERS_ADMIN, {"custom_amount": 5}),
    ("update shipping missing", "POST", rm + "/shipping-method/act_1", ORDERS_ADMIN, {"custom_amount": None}),
    ("remove shipping missing", "DELETE", rm + "/shipping-method/act_1", ORDERS_ADMIN, None),
    ("request items missing no token", "POST", rm + "/request-items", {}, {"items": []}),
])

# Promotion rules, price list prices and the layout configuration read
# (rust/app/src/admin_pricing/{promotion_rules,price_list_prices}.rs, admin/misc_reads.rs). Named
# zzzzzzz- to record after zzzzzz-admin-pricing, whose state it reads: PCT10 with one `rules`
# rule (currency code), FIX5EACH renamed FIVE-EACH (a fixed amount in eur: the disguised currency
# rule), SHIPFREE deleted. The rule batches add rules to PCT10 only, one rule per request (rules
# made in one millisecond get ULIDs in no stable order, and the answer lists them by id). Price
# lists created by earlier files have ids no input can name: their prices, a promotion created and
# given rules, and layouts written by Medusa are read in scenarios/promo-misc.json. A batch that
# fails inside the workflow makes Medusa add every existing rule of that type again (the delete
# branch's compensation re-creates the rules it read, removed or not), in one millisecond: those
# refusals go to ORDER15, which has no rules.
PROMO_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
V.update({
    "SALES_CHANNEL": first("sales_channel"),
    "TAG_SUMMER": first("product_tag", "value = 'summer'"),
    "TAG_COTTON": first("product_tag", "value = 'cotton'"),
})
rv = "/admin/promotions/rule-value-options"
pr = "/admin/promotions/${PROMO_PCT10}"
write("zzzzzzz-promo-misc.jsonl", [
    # Rule value options
    ("values region", "GET", f"{rv}/rules/region", PROMO_ADMIN, None),
    ("values currency page", "GET", f"{rv}/rules/currency_code?limit=3&offset=40", PROMO_ADMIN, None),
    ("values currency filter", "GET", f"{rv}/rules/currency_code?value=eur", PROMO_ADMIN, None),
    ("values country page", "GET", f"{rv}/rules/country?limit=5", PROMO_ADMIN, None),
    ("values country unknown value", "GET", f"{rv}/rules/country?value=zz", PROMO_ADMIN, None),
    ("values customer group", "GET", f"{rv}/rules/customer_group", PROMO_ADMIN, None),
    ("values sales channel", "GET", f"{rv}/rules/sales_channel", PROMO_ADMIN, None),
    ("values category", "GET", f"{rv}/target-rules/product_category", PROMO_ADMIN, None),
    ("values collection", "GET", f"{rv}/buy-rules/product_collection?limit=2", PROMO_ADMIN, None),
    ("values type", "GET", f"{rv}/target-rules/product_type", PROMO_ADMIN, None),
    ("values tag", "GET", f"{rv}/target-rules/product_tag?offset=1", PROMO_ADMIN, None),
    ("values shipping option type", "GET",
     f"{rv}/target-rules/shipping_option_type?application_method_target_type=shipping_methods", PROMO_ADMIN, None),
    ("values shipping option type on items", "GET", f"{rv}/target-rules/shipping_option_type", PROMO_ADMIN, None),
    ("values region on target rules", "GET", f"{rv}/target-rules/region", PROMO_ADMIN, None),
    ("values underscored type", "GET", f"{rv}/target_rules/product_tag", PROMO_ADMIN, None),
    ("values unknown attribute", "GET", f"{rv}/rules/nope", PROMO_ADMIN, None),
    ("values invalid type", "GET", f"{rv}/nope/region", PROMO_ADMIN, None),
    ("values product", "GET", f"{rv}/target-rules/product", PROMO_ADMIN, None),
    ("values q", "GET", f"{rv}/rules/region?q=eu", PROMO_ADMIN, None),
    ("values fields", "GET", f"{rv}/rules/region?fields=id", PROMO_ADMIN, None),
    ("values limit zero", "GET", f"{rv}/rules/region?limit=0", PROMO_ADMIN, None),
    ("values no token", "GET", f"{rv}/rules/region", {}, None),
    # A promotion's rules by type
    ("rules of pct10", "GET", f"{pr}/rules", PROMO_ADMIN, None),
    ("target rules of pct10 none", "GET", f"{pr}/target-rules", PROMO_ADMIN, None),
    ("buy rules of pct10", "GET", f"{pr}/buy-rules", PROMO_ADMIN, None),
    ("rules of fixed promotion", "GET", "/admin/promotions/${PROMO_FIX5EACH}/rules", PROMO_ADMIN, None),
    ("rules of order promotion", "GET", "/admin/promotions/${PROMO_ORDER15}/rules", PROMO_ADMIN, None),
    ("rules of deleted promotion", "GET", "/admin/promotions/${PROMO_SHIPFREE}/rules?application_method_type=fixed",
     PROMO_ADMIN, None),
    ("rules unknown promotion", "GET", "/admin/promotions/promo_missing/rules", PROMO_ADMIN, None),
    ("rules unknown promotion buyget", "GET",
     "/admin/promotions/promo_missing/target-rules?promotion_type=buyget", PROMO_ADMIN, None),
    ("rules unknown promotion buyget shipping", "GET",
     "/admin/promotions/promo_missing/buy-rules?promotion_type=buyget&application_method_target_type=shipping_methods",
     PROMO_ADMIN, None),
    ("rules query ignored for a promotion", "GET", f"{pr}/rules?application_method_type=fixed", PROMO_ADMIN, None),
    ("rules underscored type", "GET", f"{pr}/target_rules", PROMO_ADMIN, None),
    ("rules invalid type", "GET", f"{pr}/nope", PROMO_ADMIN, None),
    ("rules fields", "GET", f"{pr}/rules?fields=id", PROMO_ADMIN, None),
    ("rules unknown key", "GET", f"{pr}/rules?x=1", PROMO_ADMIN, None),
    ("rules no token", "GET", f"{pr}/rules", {}, None),
    # Rule batches
    ("rules batch region", "POST", f"{pr}/rules/batch", PROMO_ADMIN,
     {"create": [{"attribute": "region.id", "operator": "in", "values": ["${REGION}", "reg_gone"]}]}),
    ("rules batch sales channel", "POST", f"{pr}/rules/batch", PROMO_ADMIN,
     {"create": [{"attribute": "sales_channel_id", "operator": "eq", "values": "${SALES_CHANNEL}",
                  "description": "Web only"}], "update": [], "delete": []}),
    ("rules batch unknown attribute", "POST", f"{pr}/rules/batch", PROMO_ADMIN,
     {"create": [{"attribute": "customer.metadata.tier", "operator": "gte", "values": []}]}),
    ("target rules batch tags", "POST", f"{pr}/target-rules/batch", PROMO_ADMIN,
     {"create": [{"attribute": "items.product.tags.id", "operator": "in",
                  "values": ["${TAG_SUMMER}", "${TAG_COTTON}", "ptag_gone"]}]}),
    ("rules after batches", "GET", f"{pr}/rules", PROMO_ADMIN, None),
    ("target rules after batch", "GET", f"{pr}/target-rules", PROMO_ADMIN, None),
    ("rules batch missing promotion", "POST", "/admin/promotions/promo_missing/rules/batch", PROMO_ADMIN,
     {"create": [{"attribute": "region.id", "operator": "in", "values": ["${REGION}"]}]}),
    ("rules batch bad operator", "POST", f"{pr}/rules/batch", PROMO_ADMIN,
     {"create": [{"attribute": "region.id", "operator": "like", "values": ["${REGION}"]}]}),
    ("rules batch empty attribute", "POST", "/admin/promotions/${PROMO_ORDER15}/rules/batch", PROMO_ADMIN,
     {"create": [{"attribute": "", "operator": "in", "values": ["${REGION}"]}]}),
    ("rules batch update missing", "POST", "/admin/promotions/${PROMO_ORDER15}/rules/batch", PROMO_ADMIN,
     {"update": [{"id": "prorul_missing", "values": ["x"]}]}),
    ("rules batch empty", "POST", f"{pr}/rules/batch", PROMO_ADMIN, {}),
    ("rules batch fields", "POST", f"{pr}/rules/batch?fields=id", PROMO_ADMIN,
     {"create": [{"attribute": "region.id", "operator": "in", "values": ["${REGION}"]}]}),
    ("buy rules batch standard", "POST", f"{pr}/buy-rules/batch", PROMO_ADMIN,
     {"create": [{"attribute": "items.product.id", "operator": "in", "values": ["prod_x"]}]}),
    ("rules batch no token", "POST", f"{pr}/rules/batch", {},
     {"create": [{"attribute": "region.id", "operator": "in", "values": ["${REGION}"]}]}),
    # Price list prices (the lists made by earlier files cannot be named: scenarios/promo-misc.json)
    ("price list prices missing list", "GET", "/admin/price-lists/plist_missing/prices", PROMO_ADMIN, None),
    ("price list prices page", "GET", "/admin/price-lists/plist_missing/prices?limit=5&offset=5&fields=id",
     PROMO_ADMIN, None),
    ("price list prices order", "GET", "/admin/price-lists/plist_missing/prices?order=amount", PROMO_ADMIN, None),
    ("price list prices no token", "GET", "/admin/price-lists/plist_missing/prices", {}, None),
    # Layout configuration
    ("layout configuration none", "GET", "/admin/layouts/product.list/configuration", PROMO_ADMIN, None),
    ("layout configuration query", "GET", "/admin/layouts/product.list/configuration?x=1", PROMO_ADMIN, None),
    ("layout configuration no token", "GET", "/admin/layouts/product.list/configuration", {}, None),
    # Left to Medusa: what depends on Medusa's settings (feature flags, plugins, modules)
    ("feature flags", "GET", "/admin/feature-flags", PROMO_ADMIN, None),
    ("plugins", "GET", "/admin/plugins", PROMO_ADMIN, None),
    ("views entities flag off", "GET", "/admin/views/entities", PROMO_ADMIN, None),
    ("index details not configured", "GET", "/admin/index/details", PROMO_ADMIN, None),
])

# Admin claims (rust/app/src/admin/claims.rs): the list and retrieve on the fixture, which has no
# claim, and the refusals every write route makes before it writes (a missing claim, a missing
# order), then what those routes leave to Medusa (bodies the validators refuse, a query string,
# other credentials). Named zzzzzzzz- to record after every other file. Nothing here writes.
# Claims with items, the order change checks, the actions and the canceled request are in
# scenarios/admin-claims.json, on an order made there.
c = "/admin/claims"
cm = c + "/claim_missing"
write("zzzzzzzz-claims.jsonl", [
    ("list default", "GET", c, ORDERS_ADMIN, None),
    ("list fields and page", "GET", c + "?fields=id,type,display_id,refund_amount&limit=5&offset=1", ORDERS_ADMIN,
     None),
    ("list items", "GET", c + "?fields=id,*claim_items", ORDERS_ADMIN, None),
    ("list filter", "GET", c + "?order_id=${ORDER}", ORDERS_ADMIN, None),
    ("list star", "GET", c + "?fields=*", ORDERS_ADMIN, None),
    ("list no token", "GET", c, {}, None),
    ("one missing", "GET", cm, ORDERS_ADMIN, None),
    ("one missing fields", "GET", cm + "?fields=id,type,*claim_items", ORDERS_ADMIN, None),
    ("one missing order fields", "GET", cm + "?fields=id,order.id", ORDERS_ADMIN, None),
    ("one no token", "GET", cm, {}, None),
    ("begin missing order", "POST", c, ORDERS_ADMIN, {"type": "refund", "order_id": "order_missing",
                                                     "description": "d", "metadata": {"a": 1}}),
    ("begin replace missing order", "POST", c, ORDERS_ADMIN, {"type": "replace", "order_id": "order_missing",
                                                             "reason_id": None, "metadata": None,
                                                             "internal_note": "n"}),
    ("begin missing type", "POST", c, ORDERS_ADMIN, {"order_id": "order_missing"}),
    ("begin unknown type", "POST", c, ORDERS_ADMIN, {"type": "swap", "order_id": "order_missing"}),
    ("begin unknown key", "POST", c, ORDERS_ADMIN, {"type": "refund", "order_id": "order_missing", "items": []}),
    ("begin missing order query", "POST", c + "?fields=id", ORDERS_ADMIN,
     {"type": "refund", "order_id": "order_missing"}),
    ("begin no token", "POST", c, {}, {"type": "refund", "order_id": "order_missing"}),
    ("cancel missing", "POST", cm + "/cancel", ORDERS_ADMIN, {"no_notification": True}),
    ("cancel bad body", "POST", cm + "/cancel", ORDERS_ADMIN, {"no_notification": "yes"}),
    ("confirm request missing", "POST", cm + "/request", ORDERS_ADMIN, {}),
    ("confirm request missing any body", "POST", cm + "/request", ORDERS_ADMIN, {"anything": [1]}),
    ("cancel request missing", "DELETE", cm + "/request", ORDERS_ADMIN, None),
    ("claim items missing", "POST", cm + "/claim-items", ORDERS_ADMIN,
     {"items": [{"id": "ordli_1", "quantity": 1, "reason": "wrong_item", "metadata": None}]}),
    ("claim items bad reason", "POST", cm + "/claim-items", ORDERS_ADMIN,
     {"items": [{"id": "ordli_1", "quantity": 1, "reason": "broken"}]}),
    ("update claim item missing", "POST", cm + "/claim-items/act_1", ORDERS_ADMIN,
     {"quantity": 2, "internal_note": None, "reason_id": None}),
    ("remove claim item missing", "DELETE", cm + "/claim-items/act_1", ORDERS_ADMIN, None),
    ("inbound items missing", "POST", cm + "/inbound/items", ORDERS_ADMIN,
     {"location_id": "sloc_1", "items": [{"id": "ordli_1", "quantity": 1, "reason_id": "rr_1", "metadata": {}}]}),
    ("inbound items bad body", "POST", cm + "/inbound/items", ORDERS_ADMIN, {"items": [{"id": "ordli_1"}]}),
    ("update inbound item missing", "POST", cm + "/inbound/items/act_1", ORDERS_ADMIN, {"quantity": 1}),
    ("remove inbound item missing", "DELETE", cm + "/inbound/items/act_1", ORDERS_ADMIN, None),
    ("inbound shipping missing", "POST", cm + "/inbound/shipping-method", ORDERS_ADMIN,
     {"shipping_option_id": "${SO_STANDARD}", "custom_amount": 5}),
    ("update inbound shipping missing", "POST", cm + "/inbound/shipping-method/act_1", ORDERS_ADMIN,
     {"custom_amount": None}),
    ("remove inbound shipping missing", "DELETE", cm + "/inbound/shipping-method/act_1", ORDERS_ADMIN, None),
    ("outbound items missing", "POST", cm + "/outbound/items", ORDERS_ADMIN,
     {"items": [{"variant_id": "${VARIANT}", "quantity": 1, "unit_price": 5, "metadata": {}}]}),
    ("outbound items bad body", "POST", cm + "/outbound/items", ORDERS_ADMIN, {"items": [{"quantity": 1}]}),
    ("update outbound item missing", "POST", cm + "/outbound/items/act_1", ORDERS_ADMIN, {}),
    ("remove outbound item missing", "DELETE", cm + "/outbound/items/act_1", ORDERS_ADMIN, None),
    ("outbound shipping missing", "POST", cm + "/outbound/shipping-method", ORDERS_ADMIN,
     {"shipping_option_id": "${SO_STANDARD}", "description": "d", "metadata": {}}),
    ("outbound shipping bad body", "POST", cm + "/outbound/shipping-method", ORDERS_ADMIN, {"custom_amount": 5}),
    ("update outbound shipping missing", "POST", cm + "/outbound/shipping-method/act_1", ORDERS_ADMIN,
     {"custom_amount": 5, "internal_note": None}),
    ("remove outbound shipping missing", "DELETE", cm + "/outbound/shipping-method/act_1", ORDERS_ADMIN, None),
    ("claim items missing query", "POST", cm + "/claim-items?fields=id", ORDERS_ADMIN, {"items": []}),
    ("claim items missing no token", "POST", cm + "/claim-items", {}, {"items": []}),
])

# --- Batch 6: returns past their refusals, workflow execution step results ---------------------
# The happy paths of the return order change routes (request, receive and dismiss items, their
# action updates and removals, the return's update, the receive's cancel) need a fulfilled order
# with a return made in the same run: scenarios/admin-return-writes.json. Here: the refusals the
# new handlers keep, and the workflow engine's step routes.
rm = "/admin/returns/return_missing"
wf = "/admin/workflows-executions"
write("zzzzzzzz-returns-workflows.jsonl", [
    ("return update missing", "POST", rm, ORDERS_ADMIN, {"no_notification": True}),
    ("return update metadata missing", "POST", rm, ORDERS_ADMIN, {"metadata": {"a": 1}}),
    ("return request items missing", "POST", rm + "/request-items", ORDERS_ADMIN,
     {"items": [{"id": "ordli_1", "quantity": 1}]}),
    ("return receive items missing", "POST", rm + "/receive-items", ORDERS_ADMIN,
     {"items": [{"id": "ordli_1", "quantity": 1, "internal_note": "n"}]}),
    ("return dismiss items missing", "POST", rm + "/dismiss-items", ORDERS_ADMIN,
     {"items": [{"id": "ordli_1", "quantity": 1}]}),
    ("return update request item missing", "POST", rm + "/request-items/ordchact_1", ORDERS_ADMIN,
     {"internal_note": "n"}),
    ("return remove dismiss item missing", "DELETE", rm + "/dismiss-items/ordchact_1", ORDERS_ADMIN, None),
    ("return cancel receive missing", "DELETE", rm + "/receive", ORDERS_ADMIN, None),
    ("step success empty", "POST", wf + "/delete-products/steps/success", ORDERS_ADMIN, {}),
    ("step success no step", "POST", wf + "/delete-products/steps/success", ORDERS_ADMIN,
     {"transaction_id": "t1"}),
    ("step success bad action", "POST", wf + "/delete-products/steps/success", ORDERS_ADMIN,
     {"transaction_id": "t1", "step_id": "s1", "action": "Retry"}),
    ("step success unknown transaction", "POST", wf + "/delete-products/steps/success", ORDERS_ADMIN,
     {"transaction_id": "t1", "step_id": "s1", "response": {"ok": True}}),
    ("step success unknown workflow", "POST", wf + "/no-such-workflow/steps/success", ORDERS_ADMIN,
     {"transaction_id": "t1", "step_id": "s1"}),
    ("step success unknown key", "POST", wf + "/delete-products/steps/success", ORDERS_ADMIN,
     {"transaction_id": "t1", "step_id": "s1", "x": 1}),
    ("step success no token", "POST", wf + "/delete-products/steps/success", {},
     {"transaction_id": "t1", "step_id": "s1"}),
    ("step failure compensate", "POST", wf + "/delete-products/steps/failure", ORDERS_ADMIN,
     {"transaction_id": "t1", "step_id": "s1", "action": "COMPENSATE", "compensate_input": [1]}),
    ("step failure no transaction", "POST", wf + "/delete-products/steps/failure", ORDERS_ADMIN,
     {"step_id": "s1"}),
    ("step failure query", "POST", wf + "/delete-products/steps/failure?fields=id", ORDERS_ADMIN,
     {"transaction_id": "t1", "step_id": "s1"}),
    ("workflow run unknown", "POST", wf + "/no-such-workflow/run", ORDERS_ADMIN, {}),
])

# Admin exchanges (rust/app/src/admin/exchanges.rs): the list and retrieve on the fixture, which has
# no exchange, and the refusals every write route makes before it writes (a missing exchange, a
# missing order), then what those routes leave to Medusa (bodies the validators refuse, a query
# string, other credentials). Nothing here writes: an exchange begun on the fixture's order would leave an active
# change on it. Exchanges with items, the order change checks and the canceled request are in
# scenarios/admin-exchanges.json, on an order made there.
x = "/admin/exchanges"
xm = x + "/oexc_missing"
write("zzzzzzzz-exchanges.jsonl", [
    ("list default", "GET", x, ORDERS_ADMIN, None),
    ("list fields and page", "GET", x + "?fields=id,display_id,return_id,metadata&limit=5&offset=1", ORDERS_ADMIN,
     None),
    ("list items", "GET", x + "?fields=id,*additional_items", ORDERS_ADMIN, None),
    ("list filter", "GET", x + "?order_id=${ORDER}", ORDERS_ADMIN, None),
    ("list star", "GET", x + "?fields=*", ORDERS_ADMIN, None),
    ("list difference due", "GET", x + "?fields=id,difference_due", ORDERS_ADMIN, None),
    ("list no token", "GET", x, {}, None),
    ("one missing", "GET", xm, ORDERS_ADMIN, None),
    ("one missing fields", "GET", xm + "?fields=id,display_id", ORDERS_ADMIN, None),
    ("one missing order fields", "GET", xm + "?fields=id,order.id", ORDERS_ADMIN, None),
    ("one no token", "GET", xm, {}, None),
    ("begin missing order", "POST", x, ORDERS_ADMIN, {"order_id": "order_missing", "description": "d",
                                                     "internal_note": "n", "metadata": {"a": 1}}),
    ("begin missing order null metadata", "POST", x, ORDERS_ADMIN, {"order_id": "order_missing", "metadata": None}),
    ("begin missing order id", "POST", x, ORDERS_ADMIN, {"description": "d"}),
    ("begin unknown key", "POST", x, ORDERS_ADMIN, {"order_id": "order_missing", "no_notification": True}),
    ("begin missing order query", "POST", x + "?fields=id", ORDERS_ADMIN, {"order_id": "order_missing"}),
    ("begin no token", "POST", x, {}, {"order_id": "order_missing"}),
    ("cancel missing", "POST", xm + "/cancel", ORDERS_ADMIN, {"no_notification": True}),
    ("cancel bad body", "POST", xm + "/cancel", ORDERS_ADMIN, {"no_notification": "yes"}),
    ("confirm request missing", "POST", xm + "/request", ORDERS_ADMIN, {}),
    ("confirm request missing no body", "POST", xm + "/request", ORDERS_ADMIN, None),
    ("confirm request missing query", "POST", xm + "/request?fields=id", ORDERS_ADMIN, {}),
    ("cancel request missing", "DELETE", xm + "/request", ORDERS_ADMIN, None),
    ("inbound items missing", "POST", xm + "/inbound/items", ORDERS_ADMIN,
     {"location_id": "sloc_1", "items": [{"id": "ordli_1", "quantity": 1, "reason_id": "rr_1", "metadata": {}}]}),
    ("inbound items bad body", "POST", xm + "/inbound/items", ORDERS_ADMIN, {"items": [{"id": "ordli_1"}]}),
    ("update inbound item missing", "POST", xm + "/inbound/items/ordchact_1", ORDERS_ADMIN,
     {"quantity": 2, "internal_note": None, "reason_id": None, "metadata": None}),
    ("remove inbound item missing", "DELETE", xm + "/inbound/items/ordchact_1", ORDERS_ADMIN, None),
    ("inbound shipping missing", "POST", xm + "/inbound/shipping-method", ORDERS_ADMIN,
     {"shipping_option_id": "${SO_STANDARD}", "custom_amount": 5}),
    ("update inbound shipping missing", "POST", xm + "/inbound/shipping-method/ordchact_1", ORDERS_ADMIN,
     {"custom_amount": None}),
    ("remove inbound shipping missing", "DELETE", xm + "/inbound/shipping-method/ordchact_1", ORDERS_ADMIN, None),
    ("outbound items missing", "POST", xm + "/outbound/items", ORDERS_ADMIN,
     {"items": [{"variant_id": "${VARIANT}", "quantity": 1, "unit_price": 5, "allow_backorder": False}]}),
    ("outbound items bad body", "POST", xm + "/outbound/items", ORDERS_ADMIN, {"items": [{"quantity": 1}]}),
    ("update outbound item missing", "POST", xm + "/outbound/items/ordchact_1", ORDERS_ADMIN,
     {"quantity": 2, "internal_note": None}),
    ("update outbound item bad body", "POST", xm + "/outbound/items/ordchact_1", ORDERS_ADMIN, {"reason_id": "x"}),
    ("remove outbound item missing", "DELETE", xm + "/outbound/items/ordchact_1", ORDERS_ADMIN, None),
    ("outbound shipping missing", "POST", xm + "/outbound/shipping-method", ORDERS_ADMIN,
     {"shipping_option_id": "${SO_STANDARD}"}),
    ("outbound shipping bad body", "POST", xm + "/outbound/shipping-method", ORDERS_ADMIN, {"custom_amount": 5}),
    ("update outbound shipping missing", "POST", xm + "/outbound/shipping-method/ordchact_1", ORDERS_ADMIN,
     {"custom_amount": 5, "metadata": None}),
    ("update outbound shipping missing null amount", "POST", xm + "/outbound/shipping-method/ordchact_1",
     ORDERS_ADMIN, {"custom_amount": None}),
    ("remove outbound shipping missing", "DELETE", xm + "/outbound/shipping-method/ordchact_1", ORDERS_ADMIN, None),
    ("outbound items missing no token", "POST", xm + "/outbound/items", {}, {"items": []}),
])

# Draft order writes (rust/app/src/admin/draft_order_writes.rs): the update, the conversion and the
# /edit routes. A draft's id is made during the run and no input can name it, so the writes Rust
# answers in full (begin, request, cancel, an item's quantity) are chained in
# scenarios/draft-order-writes.json. Here the fixture order (not a draft: each workflow's own
# message) and missing ids show the refusals, and invalid bodies, query strings and missing tokens
# what goes to Medusa. Named zzzzzzzz- to record after every other file.
dw = "/admin/draft-orders"
dwo = dw + "/${ORDER}"
dwm = dw + "/order_missing"
write("zzzzzzzz-draft-orders.jsonl", [
    ("update missing metadata", "POST", dwm, ADMIN, {"metadata": {"a": 1}}),
    ("update not a draft", "POST", dwo, ADMIN, {"email": "zz-dw-1@example.com"}),
    ("update empty body not a draft", "POST", dwo, ADMIN, None),
    ("update address", "POST", dwm, ADMIN, {"shipping_address": {"city": "Lima"}}),
    ("update query", "POST", dwm + "?fields=id", ADMIN, {"email": "zz-dw-2@example.com"}),
    ("update unknown key", "POST", dwm, ADMIN, {"status": "pending"}),
    ("update no token", "POST", dwm, {}, {"email": "zz-dw-3@example.com"}),
    ("convert not a draft", "POST", dwo + "/convert-to-order", ADMIN, None),
    ("convert missing query", "POST", dwm + "/convert-to-order?fields=id", ADMIN, None),
    ("begin missing", "POST", dwm + "/edit", ADMIN, None),
    ("begin not a draft", "POST", dwo + "/edit", ADMIN, None),
    ("begin no token", "POST", dwm + "/edit", {}, None),
    ("cancel missing", "DELETE", dwm + "/edit", ADMIN, None),
    ("cancel not a draft", "DELETE", dwo + "/edit", ADMIN, None),
    ("request missing", "POST", dwm + "/edit/request", ADMIN, None),
    ("request not a draft", "POST", dwo + "/edit/request", ADMIN, None),
    ("confirm missing", "POST", dwm + "/edit/confirm", ADMIN, None),
    ("confirm not a draft", "POST", dwo + "/edit/confirm", ADMIN, None),
    ("add items not a draft", "POST", dwo + "/edit/items", ADMIN,
     {"items": [{"variant_id": "${VARIANT}", "quantity": 1}]}),
    ("add items missing title", "POST", dwm + "/edit/items", ADMIN, {"items": [{"quantity": 1}]}),
    ("add items custom missing", "POST", dwm + "/edit/items", ADMIN,
     {"items": [{"title": "Custom", "quantity": 2, "unit_price": 3}]}),
    ("item action update missing", "POST", dwm + "/edit/items/ordchact_missing", ADMIN, {"quantity": 2}),
    ("item action update no quantity", "POST", dwm + "/edit/items/ordchact_missing", ADMIN, {"unit_price": 2}),
    ("item action remove not a draft", "DELETE", dwo + "/edit/items/ordchact_missing", ADMIN, None),
    ("item update not a draft", "POST", dwo + "/edit/items/item/ordli_missing", ADMIN, {"quantity": 2}),
    ("item update price missing", "POST", dwm + "/edit/items/item/ordli_missing", ADMIN,
     {"quantity": 1, "unit_price": 5}),
    ("item update null note", "POST", dwm + "/edit/items/item/ordli_missing", ADMIN,
     {"quantity": 1, "internal_note": None}),
    ("promotions add missing", "POST", dwm + "/edit/promotions", ADMIN, {"promo_codes": ["X"]}),
    ("promotions remove not a draft", "DELETE", dwo + "/edit/promotions", ADMIN, {"promo_codes": ["X"]}),
    ("promotions add no codes", "POST", dwm + "/edit/promotions", ADMIN, {}),
    ("shipping add not a draft", "POST", dwo + "/edit/shipping-methods", ADMIN,
     {"shipping_option_id": "so_missing"}),
    ("shipping add no option", "POST", dwm + "/edit/shipping-methods", ADMIN, {"custom_amount": 2}),
    ("shipping action update missing", "POST", dwm + "/edit/shipping-methods/ordchact_missing", ADMIN,
     {"shipping_option_id": "so_missing", "custom_amount": None}),
    ("shipping action remove not a draft", "DELETE", dwo + "/edit/shipping-methods/ordchact_missing", ADMIN,
     None),
    ("shipping method update not a draft", "POST", dwo + "/edit/shipping-methods/method/ordsm_missing", ADMIN,
     {"custom_amount": 4}),
    ("shipping method remove missing", "DELETE", dwm + "/edit/shipping-methods/method/ordsm_missing", ADMIN,
     None),
])

# The order routes left (rust/app/src/admin/order_rest.rs): an order's cancel, credit lines,
# fulfillment cancel and delivery, session authorization, transfer to a guest and its accept, the
# standalone fulfillments, refunds and the order edit shipping methods. Named zzzzzzzz- to record
# after every other file (one reset for all): the fixture's ORDER is read in the state the files
# before leave it (captured and partly refunded, maybe with a requested transfer), so only what
# Medusa refuses before writing, whatever that state: missing ids, refusals that depend on rows no
# earlier file changes (ORDER's guest customer, a registered customer), bad bodies, no credential.
# Every write Rust answers is chained on orders made during the run in scenarios/order-rest.json.
REST_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
ro = "/admin/orders/${ORDER}"
mo = "/admin/orders/order_missing"
V["SESSION"] = first("payment_session")
write("zzzzzzzz-order-rest.jsonl", [
    ("cancel a missing order", "POST", mo + "/cancel", REST_ADMIN, None),
    ("cancel a missing order with fields", "POST", mo + "/cancel?fields=id", REST_ADMIN, None),
    ("cancel with a body", "POST", mo + "/cancel", REST_ADMIN, {"reason": "x"}),
    ("cancel no token", "POST", mo + "/cancel", {}, None),
    ("credit line missing order", "POST", mo + "/credit-lines", REST_ADMIN,
     {"amount": 1, "reference": "manual", "reference_id": "x"}),
    ("credit line no reference", "POST", ro + "/credit-lines", REST_ADMIN, {"amount": 1}),
    ("credit line string amount", "POST", ro + "/credit-lines", REST_ADMIN,
     {"amount": "1", "reference": "manual", "reference_id": "x"}),
    ("fulfillment cancel missing order", "POST", mo + "/fulfillments/ful_missing/cancel", REST_ADMIN, {}),
    ("fulfillment cancel not the order's", "POST", ro + "/fulfillments/ful_missing/cancel", REST_ADMIN, {}),
    ("fulfillment cancel additional data", "POST", ro + "/fulfillments/ful_missing/cancel", REST_ADMIN,
     {"additional_data": {"a": 1}}),
    ("fulfillment cancel no token", "POST", ro + "/fulfillments/ful_missing/cancel", {}, {}),
    ("deliver a missing fulfillment", "POST", ro + "/fulfillments/ful_missing/mark-as-delivered",
     REST_ADMIN, {}),
    ("deliver a missing fulfillment of a missing order", "POST",
     mo + "/fulfillments/ful_missing/mark-as-delivered", REST_ADMIN, {"no_notification": True}),
    ("deliver an unknown key", "POST", ro + "/fulfillments/ful_missing/mark-as-delivered", REST_ADMIN,
     {"note": "x"}),
    ("authorize an authorized session", "POST", ro + "/payment-sessions/authorize", REST_ADMIN,
     {"payment_session_id": "${SESSION}"}),
    ("authorize a missing session of a missing order", "POST", mo + "/payment-sessions/authorize",
     REST_ADMIN, {"payment_session_id": "payses_missing"}),
    ("authorize without session", "POST", ro + "/payment-sessions/authorize", REST_ADMIN, {}),
    ("guest to the order's own customer", "POST", ro + "/transfer/guest", REST_ADMIN,
     {"email": "buyer@example.com"}),
    ("guest to the order's own customer in capitals", "POST", ro + "/transfer/guest?fields=id",
     REST_ADMIN, {"email": "BUYER@example.com", "description": "x"}),
    ("guest to a registered customer", "POST", ro + "/transfer/guest", REST_ADMIN,
     {"email": "ana@example.com"}),
    ("guest missing order", "POST", mo + "/transfer/guest", REST_ADMIN, {"email": "x@example.com"}),
    ("guest bad email", "POST", ro + "/transfer/guest", REST_ADMIN, {"email": "nope"}),
    ("guest unknown key", "POST", ro + "/transfer/guest", REST_ADMIN, {"email": "x@example.com", "x": 1}),
    ("guest no token", "POST", ro + "/transfer/guest", {}, {"email": "x@example.com"}),
    ("accept missing order", "POST", "/store/orders/order_missing/transfer/accept", KEY, {"token": "x"}),
    ("accept empty token", "POST", "/store/orders/order_missing/transfer/accept", KEY, {"token": ""}),
    ("accept no key", "POST", "/store/orders/order_missing/transfer/accept", {}, {"token": "x"}),
    ("shipping options missing order", "GET", mo + "/shipping-options", REST_ADMIN, None),
    ("shipping options with a query", "GET", mo + "/shipping-options?fields=id", REST_ADMIN, None),
    ("shipping options no token", "GET", mo + "/shipping-options", {}, None),
    ("standalone cancel missing", "POST", "/admin/fulfillments/ful_missing/cancel", REST_ADMIN, None),
    ("standalone cancel missing with fields", "POST", "/admin/fulfillments/ful_missing/cancel?fields=id",
     REST_ADMIN, {}),
    ("standalone ship missing", "POST", "/admin/fulfillments/ful_missing/shipment", REST_ADMIN,
     {"labels": [{"tracking_number": "T", "tracking_url": "https://t.example.com/1",
                  "label_url": "https://l.example.com/1"}]}),
    ("standalone ship no labels key", "POST", "/admin/fulfillments/ful_missing/shipment", REST_ADMIN, {}),
    ("standalone create missing location", "POST", "/admin/fulfillments", REST_ADMIN,
     {"location_id": "sloc_missing", "provider_id": "manual_manual", "order_id": "${ORDER}",
      "delivery_address": {"first_name": "Rita"}, "items": [], "labels": [], "data": None,
      "metadata": None}),
    ("standalone create other provider", "POST", "/admin/fulfillments", REST_ADMIN,
     {"location_id": "sloc_missing", "provider_id": "other", "order_id": "${ORDER}",
      "delivery_address": {}, "items": [], "labels": [], "data": None, "metadata": None}),
    ("standalone create no token", "POST", "/admin/fulfillments", {}, {}),
    ("refund a missing payment", "POST", "/admin/payments/pay_missing/refund", REST_ADMIN, {"amount": 1}),
    ("refund past the captures", "POST", "/admin/payments/${PAYMENT}/refund", REST_ADMIN,
     {"amount": 100000, "note": "too much"}),
    ("refund zero", "POST", "/admin/payments/${PAYMENT}/refund", REST_ADMIN, {"amount": 0}),
    ("refund an unknown key", "POST", "/admin/payments/${PAYMENT}/refund", REST_ADMIN,
     {"amount": 1, "x": 1}),
    ("refund no token", "POST", "/admin/payments/${PAYMENT}/refund", {}, {"amount": 1}),
    ("edit add method missing order", "POST", "/admin/order-edits/order_missing/shipping-method",
     REST_ADMIN, {"shipping_option_id": "so_missing"}),
    ("edit add method no option", "POST", "/admin/order-edits/order_missing/shipping-method",
     REST_ADMIN, {"custom_amount": 2}),
    ("edit update method missing order", "POST",
     "/admin/order-edits/order_missing/shipping-method/ordchact_missing", REST_ADMIN, {"custom_amount": 2}),
    ("edit update method null amount", "POST",
     "/admin/order-edits/order_missing/shipping-method/ordchact_missing", REST_ADMIN, {"custom_amount": None}),
    ("edit delete method missing order", "DELETE",
     "/admin/order-edits/order_missing/shipping-method/ordchact_missing", REST_ADMIN, None),
    ("edit delete method no token", "DELETE",
     "/admin/order-edits/order_missing/shipping-method/ordchact_missing", {}, None),
])

# Admin products: deletes, batches, variant inventory links and images (rust/app/src/admin_catalog/
# product_batches.rs). Named zzzzzzzz- to record after every other file (one reset for all). Nothing
# here changes a row of the fixture: the cases answered in Rust are the ones that write nothing
# (unknown ids, empty batches, a link that is not there, Medusa's 404); the writes are chained in
# scenarios/admin-product-batches.json, on products the scenario creates.
PB_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
PB_PROD = sql("select id from product where handle = 'shorts'")
PB_VARIANT = sql(f"select id from product_variant where product_id = '{PB_PROD}' and deleted_at is null "
                 "order by id limit 1")
pbp = f"/admin/products/{PB_PROD}"
pbl = f"{pbp}/variants/{PB_VARIANT}/inventory-items"
write("zzzzzzzz-admin-products.jsonl", [
    ("link update no link", "POST", f"{pbl}/iitem_missing", PB_ADMIN, {"required_quantity": 2}),
    ("link update no link fields", "POST", f"{pbl}/iitem_missing?fields=id", PB_ADMIN, {"required_quantity": 2}),
    ("link update fraction", "POST", f"{pbl}/iitem_missing?fields=id", PB_ADMIN, {"required_quantity": 1.5}),
    ("link update string quantity", "POST", f"{pbl}/iitem_missing", PB_ADMIN, {"required_quantity": "2"}),
    ("link update extra key", "POST", f"{pbl}/iitem_missing", PB_ADMIN, {"required_quantity": 2, "x": 1}),
    ("link update order query", "POST", f"{pbl}/iitem_missing?order=id", PB_ADMIN, {"required_quantity": 2}),
    ("link update no token", "POST", f"{pbl}/iitem_missing", {}, {"required_quantity": 2}),
    ("link dismiss unknown variant", "DELETE",
     f"{pbp}/variants/variant_missing/inventory-items/iitem_missing?fields=id", PB_ADMIN, None),
    ("link dismiss no link", "DELETE", f"{pbl}/iitem_missing?fields=id,title,sku", PB_ADMIN, None),
    ("link dismiss no link default fields", "DELETE", f"{pbl}/iitem_missing", PB_ADMIN, None),
    ("link dismiss no token", "DELETE", f"{pbl}/iitem_missing", {}, None),
    ("links batch empty", "POST", f"{pbp}/variants/inventory-items/batch", PB_ADMIN, {}),
    ("links batch update no link", "POST", f"{pbp}/variants/inventory-items/batch", PB_ADMIN,
     {"update": [{"variant_id": PB_VARIANT, "inventory_item_id": "iitem_missing", "required_quantity": 1}]}),
    ("links batch delete no link", "POST", f"{pbp}/variants/inventory-items/batch", PB_ADMIN,
     {"delete": [{"variant_id": PB_VARIANT, "inventory_item_id": "iitem_missing"}]}),
    ("links batch extra key", "POST", f"{pbp}/variants/inventory-items/batch", PB_ADMIN,
     {"delete": [{"variant_id": PB_VARIANT, "inventory_item_id": "iitem_missing", "x": 1}]}),
    ("links batch fields", "POST", f"{pbp}/variants/inventory-items/batch?fields=id", PB_ADMIN, {}),
    ("links batch same pair twice", "POST", f"{pbp}/variants/inventory-items/batch", PB_ADMIN,
     {"update": [{"variant_id": PB_VARIANT, "inventory_item_id": "iitem_missing", "required_quantity": 1}],
      "delete": [{"variant_id": PB_VARIANT, "inventory_item_id": "iitem_missing"}]}),
    ("variants batch empty", "POST", f"{pbp}/variants/batch", PB_ADMIN, {}),
    ("variants batch empty fields", "POST", f"{pbp}/variants/batch?fields=id,title", PB_ADMIN,
     {"create": [], "update": [], "delete": []}),
    ("variants batch delete unknown", "POST", f"{pbp}/variants/batch", PB_ADMIN, {"delete": ["variant_missing"]}),
    ("variants batch update unknown", "POST", f"{pbp}/variants/batch", PB_ADMIN,
     {"update": [{"id": "variant_missing", "title": "x"}]}),
    ("variants batch create existing combination", "POST", f"{pbp}/variants/batch?fields=id", PB_ADMIN,
     {"create": [{"title": "Again", "options": {"Size": "S"}, "prices": [{"currency_code": "eur", "amount": 1}]}]}),
    ("variants batch delete unknown on unknown product", "POST", "/admin/products/prod_missing/variants/batch",
     PB_ADMIN, {"delete": ["variant_missing_too"]}),
    ("variants batch bad key", "POST", f"{pbp}/variants/batch", PB_ADMIN, {"remove": []}),
    ("variants batch no token", "POST", f"{pbp}/variants/batch", {}, {}),
    ("products batch empty", "POST", "/admin/products/batch", PB_ADMIN, {}),
    ("products batch empty fields", "POST", "/admin/products/batch?fields=id,title", PB_ADMIN,
     {"create": [], "update": [], "delete": []}),
    ("products batch delete unknown", "POST", "/admin/products/batch", PB_ADMIN, {"delete": ["prod_missing"]}),
    ("products batch update unknown", "POST", "/admin/products/batch", PB_ADMIN,
     {"update": [{"id": "prod_missing", "title": "x"}]}),
    ("products batch create no options", "POST", "/admin/products/batch", PB_ADMIN,
     {"create": [{"title": "Case Batch No Options", "options": [], "variants": []}]}),
    ("products batch no token", "POST", "/admin/products/batch", {}, {}),
    ("product delete unknown", "DELETE", "/admin/products/prod_missing", PB_ADMIN, None),
    ("product delete unknown query", "DELETE", "/admin/products/prod_missing?fields=id", PB_ADMIN, None),
    ("product delete no token", "DELETE", "/admin/products/prod_missing", {}, None),
    ("image variants batch unknown image", "POST", f"{pbp}/images/img_missing/variants/batch", PB_ADMIN,
     {"remove": [PB_VARIANT]}),
    ("variant images batch empty", "POST", f"{pbp}/variants/{PB_VARIANT}/images/batch", PB_ADMIN, {}),
    ("variant images batch unknown image", "POST", f"{pbp}/variants/{PB_VARIANT}/images/batch", PB_ADMIN,
     {"remove": ["img_missing"]}),
    ("options batch bad key", "POST", f"{pbp}/options/batch", PB_ADMIN, {"replace": []}),
    ("options batch update values", "POST", f"{pbp}/options/batch", PB_ADMIN,
     {"update": [{"product_option_id": "opt_missing", "add": ["x"]}]}),
    ("options batch no token", "POST", f"{pbp}/options/batch", {}, {"add": ["opt_missing"]}),
])

# The small catalog writes of batch 6 (rust/app/src/admin_catalog/catalog_small.rs,
# admin_pricing/{promotion_rules,pricing_batches}.rs, admin_inventory/level_batches.rs): products
# of a category, buy rules, price list price deletions and inventory level batches. Named
# zzzzzzzz- to record after every other file. Each write here leaves the fixture as it found it
# (a product linked to a category and unlinked again, a level's incoming stock raised and set back
# to 0), so no later case sees a change. A buy-get promotion, price lists with prices and new
# levels have ids no input can name: scenarios/catalog-small.json chains them. Here also what Rust
# leaves to Medusa that Medusa refuses (unknown lists and promotions, levels with stock or
# reservations, several levels at once, unknown keys).
CS_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
V.update({
    "CS_WRAP": sql("select id from product where handle = 'gift-wrap'"),
    "CS_PANTS": sql("select id from product where handle = 'sweatpants'"),
    "CS_MERCH": first("product_category", "handle = 'merch'"),
    "CS_PANTS_CAT": first("product_category", "handle = 'pants'"),
    "CS_ITEM": first("inventory_item", "sku = 'SHIRT-S-BLACK'"),
    "CS_ITEM_RESERVED": first("inventory_item", "sku = 'SWEATSHIRT-XL'"),
    "CS_LOC": first("stock_location"),
})
V["CS_LEVEL"] = first("inventory_level", f"inventory_item_id = '{V['CS_ITEM']}'")
V["CS_LEVEL_RESERVED"] = first("inventory_level", f"inventory_item_id = '{V['CS_ITEM_RESERVED']}'")
cp = "/admin/product-categories/${CS_MERCH}/products"
il = "/admin/inventory-items/${CS_ITEM}/location-levels/batch"
gl = "/admin/inventory-items/location-levels/batch"
write("zzzzzzzz-catalog-small.jsonl", [
    # Products of a category
    ("category link product", "POST", cp, CS_ADMIN, {"add": ["${CS_WRAP}"]}),
    ("category products after link", "GET", "/admin/products/${CS_WRAP}?fields=id,categories.id", CS_ADMIN, None),
    ("category link product already in", "POST", "/admin/product-categories/${CS_PANTS_CAT}/products", CS_ADMIN,
     {"add": ["${CS_PANTS}"]}),
    ("category unlink product fields", "POST", cp + "?fields=id,name,handle", CS_ADMIN,
     {"remove": ["${CS_WRAP}"], "add": []}),
    ("category unlink product not in", "POST", cp, CS_ADMIN, {"remove": ["${CS_WRAP}"]}),
    ("category link unknown product", "POST", cp, CS_ADMIN, {"add": ["prod_missing"]}),
    ("category link nothing", "POST", cp, CS_ADMIN, {}),
    ("category link unknown key", "POST", cp, CS_ADMIN, {"add": ["${CS_WRAP}"], "x": 1}),
    ("category link not a list", "POST", cp, CS_ADMIN, {"add": "${CS_WRAP}"}),
    ("category link query", "POST", cp + "?limit=1", CS_ADMIN, {"add": []}),
    ("category link unknown category", "POST", "/admin/product-categories/pcat_missing2/products", CS_ADMIN,
     {"add": []}),
    ("category link no token", "POST", cp, {}, {"add": ["${CS_WRAP}"]}),
    ("category products after", "GET", "/admin/products/${CS_WRAP}?fields=id,categories.id", CS_ADMIN, None),
    # Buy rules (a buy-get promotion is made in the scenario)
    ("buy rules batch missing promotion", "POST", "/admin/promotions/promo_missing/buy-rules/batch", CS_ADMIN,
     {"create": [{"attribute": "items.product.id", "operator": "in", "values": ["prod_x"]}]}),
    ("buy rules batch update", "POST", "/admin/promotions/promo_missing/buy-rules/batch", CS_ADMIN,
     {"update": [{"id": "prorul_missing", "values": ["x"]}]}),
    ("buy rules batch no token", "POST", "/admin/promotions/promo_missing/buy-rules/batch", {},
     {"create": [{"attribute": "items.product.id", "operator": "in", "values": ["prod_x"]}]}),
    # Price list prices (lists with prices are made in the scenario)
    ("price batch missing list", "POST", "/admin/price-lists/plist_missing/prices/batch", CS_ADMIN,
     {"delete": ["price_missing"]}),
    ("price batch missing list empty", "POST", "/admin/price-lists/plist_missing/prices/batch", CS_ADMIN, {}),
    # A variant with a price set: one without races the list's 404 in Medusa's parallel branches.
    ("price batch create missing list", "POST", "/admin/price-lists/plist_missing/prices/batch", CS_ADMIN,
     {"create": [{"variant_id": "${VARIANT}", "amount": 1, "currency_code": "eur"}]}),
    ("price batch no token", "POST", "/admin/price-lists/plist_missing/prices/batch", {}, {"delete": []}),
    ("price list products missing list", "POST", "/admin/price-lists/plist_missing/products", CS_ADMIN,
     {"remove": ["${CS_WRAP}"]}),
    ("price list products remove nothing", "POST", "/admin/price-lists/plist_missing/products", CS_ADMIN,
     {"remove": []}),
    ("price list products no remove", "POST", "/admin/price-lists/plist_missing/products", CS_ADMIN, {}),
    # Inventory level batches on the fixture's levels
    ("item levels batch update incoming", "POST", il, CS_ADMIN,
     {"update": [{"location_id": "${CS_LOC}", "incoming_quantity": 4}]}),
    ("item levels batch update same", "POST", il, CS_ADMIN,
     {"update": [{"location_id": "${CS_LOC}", "incoming_quantity": 4}], "create": [], "delete": []}),
    ("levels batch update back", "POST", gl, CS_ADMIN,
     {"update": [{"inventory_item_id": "${CS_ITEM}", "location_id": "${CS_LOC}", "incoming_quantity": 0}]}),
    ("item levels batch empty", "POST", il, CS_ADMIN, {}),
    ("levels batch empty", "POST", gl, CS_ADMIN, {}),
    ("levels batch delete missing", "POST", gl, CS_ADMIN, {"delete": ["ilev_missing"]}),
    ("item levels batch delete missing forced", "POST", il, CS_ADMIN, {"delete": ["ilev_missing"], "force": True}),
    ("item levels batch delete with stock", "POST", il, CS_ADMIN, {"delete": ["${CS_LEVEL}"]}),
    ("levels batch delete reserved forced", "POST", gl, CS_ADMIN,
     {"delete": ["${CS_LEVEL_RESERVED}"], "force": True}),
    ("item levels batch update missing item", "POST", "/admin/inventory-items/iitem_missing/location-levels/batch",
     CS_ADMIN, {"update": [{"location_id": "${CS_LOC}", "stocked_quantity": 1}]}),
    ("item levels batch update with id", "POST", il, CS_ADMIN,
     {"update": [{"id": "${CS_LEVEL}", "location_id": "${CS_LOC}", "incoming_quantity": 0}]}),
    ("item levels batch create existing", "POST", il, CS_ADMIN, {"create": [{"location_id": "${CS_LOC}"}]}),
    ("levels batch two updates", "POST", gl, CS_ADMIN,
     {"update": [{"inventory_item_id": "${CS_ITEM}", "location_id": "${CS_LOC}", "incoming_quantity": 0},
                 {"inventory_item_id": "${CS_ITEM_RESERVED}", "location_id": "${CS_LOC}", "incoming_quantity": 0}]}),
    ("levels batch unknown key", "POST", gl, CS_ADMIN, {"delete": [], "x": 1}),
    ("levels batch negative", "POST", gl, CS_ADMIN,
     {"update": [{"inventory_item_id": "${CS_ITEM}", "location_id": "${CS_LOC}", "incoming_quantity": -1}]}),
    ("levels batch query", "POST", gl + "?fields=id", CS_ADMIN, {}),
    ("levels batch no token", "POST", gl, {}, {}),
    ("item levels after", "GET", "/admin/inventory-items/${CS_ITEM}/location-levels?fields=id,stocked_quantity,"
     "incoming_quantity,reserved_quantity", CS_ADMIN, None),
])

# The RBAC routes (rust/app/src/rbac.rs): `/rbac/*` and `/admin/users/:id/roles(/:role_id)`. Their
# route files are disabled while the RBAC module is not installed, as in this plain Medusa, so an
# authenticated request meets Express's `404 Cannot <METHOD> <path>` page. Every endpoint and method
# once with the admin's token (and a query string, and bodies the parsers take), then what goes to
# Medusa: no token or another actor's (its 401s), an `Origin`, a JSON array or string body, a path
# that needs encoding, a method no route file exports. Nothing here writes.
rb = "/rbac/roles/role_missing"
write("zzzzzzzz-rbac.jsonl", [
    ("me permissions", "GET", "/rbac/me/permissions", ADMIN, None),
    ("me permissions scope", "GET", "/rbac/me/permissions?scope=store&scope_id=x", ADMIN, None),
    ("policies list", "GET", "/rbac/policies", ADMIN, None),
    ("policies list query", "GET", "/rbac/policies?limit=5&fields=id", ADMIN, None),
    ("policies create", "POST", "/rbac/policies", ADMIN,
     {"key": "product:read", "resource": "product", "operation": "read"}),
    ("policies assignable", "GET", "/rbac/policies/assignable", ADMIN, None),
    ("policy retrieve", "GET", "/rbac/policies/rpol_missing", ADMIN, None),
    ("policy update", "POST", "/rbac/policies/rpol_missing", ADMIN, {"name": "x"}),
    ("policy delete", "DELETE", "/rbac/policies/rpol_missing", ADMIN, None),
    ("policy roles", "GET", "/rbac/policies/rpol_missing/roles", ADMIN, None),
    ("roles list", "GET", "/rbac/roles", ADMIN, None),
    ("roles create", "POST", "/rbac/roles", ADMIN, {"name": "Editor"}),
    ("roles create empty body", "POST", "/rbac/roles", ADMIN, {}),
    ("roles assignable", "GET", "/rbac/roles/assignable", ADMIN, None),
    ("role retrieve", "GET", rb, ADMIN, None),
    ("role update", "POST", rb, ADMIN, {"name": "Editor 2"}),
    ("role delete", "DELETE", rb, ADMIN, None),
    ("role policies", "GET", f"{rb}/policies", ADMIN, None),
    ("role policies add", "POST", f"{rb}/policies", ADMIN, {"policies": ["rpol_missing"]}),
    ("role policies remove", "DELETE", f"{rb}/policies", ADMIN, {"policies": ["rpol_missing"]}),
    ("role policy remove", "DELETE", f"{rb}/policies/rpol_missing", ADMIN, None),
    ("role users", "GET", f"{rb}/users", ADMIN, None),
    ("role users assign", "POST", f"{rb}/users", ADMIN, {"users": ["${USER}"]}),
    ("role users remove", "DELETE", f"{rb}/users", ADMIN, {"users": ["${USER}"]}),
    ("role assignments", "GET", f"{rb}/assignments", ADMIN, None),
    ("role assignments create", "POST", f"{rb}/assignments", ADMIN,
     {"assignments": [{"reference": "user", "reference_id": "${USER}"}]}),
    ("role assignments remove", "DELETE", f"{rb}/assignments", ADMIN,
     {"assignments": [{"reference": "user", "reference_id": "${USER}"}]}),
    ("user roles", "GET", "/admin/users/${USER}/roles", ADMIN, None),
    ("user roles query", "GET", "/admin/users/${USER}/roles?limit=1", ADMIN, None),
    ("user roles assign", "POST", "/admin/users/${USER}/roles", ADMIN,
     {"assignments": [{"role_id": "role_missing"}]}),
    ("user roles unassign", "DELETE", "/admin/users/${USER}/roles", ADMIN,
     {"assignments": [{"role_id": "role_missing"}]}),
    ("user role unassign", "DELETE", "/admin/users/${USER}/roles/role_missing", ADMIN, None),
    ("user roles unknown user", "GET", "/admin/users/user_missing/roles", ADMIN, None),
    # Left to Medusa
    ("roles no token", "GET", "/rbac/roles", {}, None),
    ("roles customer token", "GET", "/rbac/roles", CUSTOMER_AUTH, None),
    ("roles create no token", "POST", "/rbac/roles", {}, {"name": "Editor"}),
    ("user roles no token", "GET", "/admin/users/${USER}/roles", {}, None),
    ("roles origin", "GET", "/rbac/roles", {**ADMIN, "origin": "http://localhost:9000"}, None),
    ("roles array body", "POST", "/rbac/roles", ADMIN, [{"name": "Editor"}]),
    ("roles string body", "POST", "/rbac/roles", ADMIN, "Editor"),
    ("role encoded path", "GET", "/rbac/roles/a%20b", ADMIN, None),
    ("user role other method", "POST", "/admin/users/${USER}/roles/role_missing", ADMIN, {}),
    ("me permissions post", "POST", "/rbac/me/permissions", ADMIN, {}),
])

# Settings-like admin routes behind feature flags or optional modules, and the layout writes
# (rust/app/src/admin/settings_reads.rs). Named zzzzzzzz- to record after every other file. The
# reference Medusa runs with its default configuration: the `view_configurations` flag is off
# (views and property labels answer 404), the index and audit modules are not installed. The
# layout writes use zones of their own (`s8.*`), so no other file's layouts matter.
SR_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
vw = "/admin/views/orders"
pl = "/admin/property-labels"
ly = "/admin/layouts"
write("zzzzzzzz-admin-settings.jsonl", [
    # Views: the view_configurations flag is off
    ("views entities", "GET", "/admin/views/entities", SR_ADMIN, None),
    ("views columns", "GET", f"{vw}/columns", SR_ADMIN, None),
    ("views columns query", "GET", f"{vw}/columns?fields=id", SR_ADMIN, None),
    ("views configurations", "GET", f"{vw}/configurations", SR_ADMIN, None),
    ("views configuration one", "GET", f"{vw}/configurations/vconf_missing", SR_ADMIN, None),
    ("views configuration active", "GET", f"{vw}/configurations/active", SR_ADMIN, None),
    ("views create", "POST", f"{vw}/configurations", SR_ADMIN,
     {"name": "Mine", "configuration": {"visible_columns": ["id"], "column_order": ["id"]}}),
    ("views update", "POST", f"{vw}/configurations/vconf_missing", SR_ADMIN, {"name": "Other"}),
    ("views set active", "POST", f"{vw}/configurations/active", SR_ADMIN, {"view_configuration_id": None}),
    ("views delete", "DELETE", f"{vw}/configurations/vconf_missing", SR_ADMIN, None),
    ("views create empty body", "POST", f"{vw}/configurations", SR_ADMIN, {}),
    ("views no token", "GET", f"{vw}/configurations", {}, None),
    ("views create no token", "POST", f"{vw}/configurations", {}, {"name": "x"}),
    # Property labels: the same flag
    ("property labels", "GET", pl, SR_ADMIN, None),
    ("property labels query", "GET", f"{pl}?limit=5&entity=product", SR_ADMIN, None),
    ("property label one", "GET", f"{pl}/plabel_missing", SR_ADMIN, None),
    ("property label create", "POST", pl, SR_ADMIN, {"entity": "product", "property": "title", "label": "Name"}),
    ("property label update", "POST", f"{pl}/plabel_missing", SR_ADMIN, {"label": "Other"}),
    ("property label delete", "DELETE", f"{pl}/plabel_missing", SR_ADMIN, None),
    ("property labels batch", "POST", f"{pl}/batch", SR_ADMIN, {"create": [], "update": [], "delete": []}),
    ("property labels no token", "GET", pl, {}, None),
    # The index module is not installed
    ("index details", "GET", "/admin/index/details", SR_ADMIN, None),
    ("index details query", "GET", "/admin/index/details?x=1", SR_ADMIN, None),
    ("index sync", "POST", "/admin/index/sync", SR_ADMIN, {"strategy": "full"}),
    ("index sync empty body", "POST", "/admin/index/sync", SR_ADMIN, {}),
    ("index details no token", "GET", "/admin/index/details", {}, None),
    # The audit module is not installed
    ("audit logs", "GET", "/admin/audit-logs", SR_ADMIN, None),
    ("audit log one", "GET", "/admin/audit-logs/alog_missing", SR_ADMIN, None),
    ("audit logs no token", "GET", "/admin/audit-logs", {}, None),
    # Layout writes
    ("layout personal set", "POST", f"{ly}/s8.orders/configuration", SR_ADMIN,
     {"configuration": {"widgets": {"summary": {"hidden": True, "order": 2}, "notes": {"section": "side"}}}}),
    ("layout personal replace", "POST", f"{ly}/s8.orders/configuration", SR_ADMIN,
     {"is_default": False, "configuration": {"widgets": {"notes": {"order": -1, "hidden": False}}}}),
    ("layout default set", "POST", f"{ly}/s8.orders/configuration", SR_ADMIN,
     {"is_default": True, "configuration": {"widgets": {}}}),
    ("layout after default", "GET", f"{ly}/s8.orders/configuration", SR_ADMIN, None),
    ("layout default replace", "POST", f"{ly}/s8.orders/configuration", SR_ADMIN,
     {"is_default": True, "configuration": {"widgets": {"activity": {"section": "main", "order": 10}}}}),
    ("layout default other zone", "POST", f"{ly}/s8.details/configuration", SR_ADMIN,
     {"is_default": True, "configuration": {"widgets": {"x": {}}}}),
    ("layout clear", "DELETE", f"{ly}/s8.orders/configuration", SR_ADMIN, None),
    ("layout after clear", "GET", f"{ly}/s8.orders/configuration", SR_ADMIN, None),
    ("layout clear again", "DELETE", f"{ly}/s8.orders/configuration", SR_ADMIN, None),
    ("layout clear never set", "DELETE", f"{ly}/s8.none/configuration", SR_ADMIN, None),
    ("layout personal after clear", "POST", f"{ly}/s8.orders/configuration", SR_ADMIN,
     {"configuration": {"widgets": {"summary": {"hidden": False}}}}),
    ("layout after personal", "GET", f"{ly}/s8.orders/configuration", SR_ADMIN, None),
    ("layout unknown key ignored", "POST", f"{ly}/s8.keys/configuration", SR_ADMIN,
     {"configuration": {"widgets": {"a": {"hidden": True, "color": "red"}}, "extra": 1}, "other": True}),
    ("layout fraction order", "POST", f"{ly}/s8.frac/configuration", SR_ADMIN,
     {"configuration": {"widgets": {"a": {"order": 1.5}}}}),
    ("layout no configuration", "POST", f"{ly}/s8.bad/configuration", SR_ADMIN, {"is_default": True}),
    ("layout bad widget", "POST", f"{ly}/s8.bad/configuration", SR_ADMIN,
     {"configuration": {"widgets": {"a": {"hidden": "yes"}}}}),
    ("layout query", "POST", f"{ly}/s8.bad/configuration?fields=id", SR_ADMIN, {"configuration": {"widgets": {}}}),
    ("layout set no token", "POST", f"{ly}/s8.bad/configuration", {}, {"configuration": {"widgets": {}}}),
    ("layout clear no token", "DELETE", f"{ly}/s8.bad/configuration", {}, None),
    # Translations
    ("translation entities unknown type", "GET", "/admin/translations/entities?type=nope", SR_ADMIN, None),
    ("translation entities unknown type page", "GET", "/admin/translations/entities?type=nope&limit=5",
     SR_ADMIN, None),
    ("translation entities tags", "GET", "/admin/translations/entities?type=product_tag", SR_ADMIN, None),
    ("translation entities no type", "GET", "/admin/translations/entities", SR_ADMIN, None),
    ("translation settings", "GET", "/admin/translations/settings", SR_ADMIN, None),
    ("translation statistics", "GET", "/admin/translations/statistics?locales=fr-FR&entity_types=product_tag",
     SR_ADMIN, None),
    # Left to Medusa: what depends on Medusa's configuration or the search module's code-defined
    # indexes. `GET /admin/modules` lists the module keys in an order that changes between runs:
    # left out.
    ("feature flags", "GET", "/admin/feature-flags", SR_ADMIN, None),
    ("plugins", "GET", "/admin/plugins", SR_ADMIN, None),
    ("search", "GET", "/admin/search?q=shorts&entity=product", SR_ADMIN, None),
    ("search indexes", "GET", "/admin/search-indexes", SR_ADMIN, None),
    ("search index delete", "DELETE", "/admin/search-indexes/product", SR_ADMIN, None),
])

# MFA, cloud auth, files, imports, exports and the payment webhook (rust/app/src/auth_mfa.rs,
# admin/files_exports.rs). Named zzzzzzzz- to record after every other file. Nothing here writes:
# the plain Medusa has no MFA encryption key, so no factor can be enrolled, and the uploads,
# exports and webhooks that would write (a file named by Date.now(), a background workflow, a
# delayed event with the request's headers) are left out: their answers differ between runs.
MFA = {"authorization": "Bearer " + jwt(admin_claims)}
MFA_PENDING = {"authorization": "Bearer " + jwt({**admin_claims, "mfa_enabled": True})}
MFA_DONE = {"authorization": "Bearer " + jwt({**admin_claims, "mfa_enabled": True,
                                                "mfa_challenge_completed_at": "2026-12-01T00:00:00.000Z"})}
MFA_CUSTOMER = {"authorization": f"Bearer {V['TOKEN']}"}
MFA_ACTORLESS = {"authorization": "Bearer " + jwt({**admin_claims, "actor_id": ""})}
MFA_EMAIL = {"authorization": "Bearer " + jwt({**admin_claims, "actor_id": "",
                                                 "user_metadata": {"email": "admin@example.com"}})}
MFA_NO_IDENTITY = {"authorization": "Bearer " + jwt({**admin_claims, "auth_identity_id": "authid_missing"})}
rc = "/auth/mfa/recovery-codes"
fa = "/auth/mfa/factors"
ch = "/auth/mfa/challenges/authmfachal_missing/verify"
write("zzzzzzzz-mfa-uploads.jsonl", [
    # Recovery codes
    ("recovery codes no token", "POST", rc, {}, {}),
    ("recovery codes no factor", "POST", rc, MFA, {}),
    ("recovery codes count", "POST", rc, MFA, {"count": 5}),
    ("recovery codes count zero", "POST", rc, MFA, {"count": 0}),
    ("recovery codes count string", "POST", rc, MFA, {"count": "x"}),
    ("recovery codes count fraction", "POST", rc, MFA, {"count": 1.5}),
    ("recovery codes count too big", "POST", rc, MFA, {"count": 51}),
    ("recovery codes count null", "POST", rc, MFA, {"count": None}),
    ("recovery codes count small fraction", "POST", rc, MFA, {"count": 0.5}),
    ("recovery codes unknown key", "POST", rc, MFA, {"x": 1}),
    ("recovery codes unknown key and bad count", "POST", rc, MFA, {"x": 1, "count": 0}),
    ("recovery codes no body", "POST", rc, MFA, None),
    ("recovery codes mfa pending", "POST", rc, MFA_PENDING, {}),
    ("recovery codes mfa done", "POST", rc, MFA_DONE, {}),
    ("recovery codes customer", "POST", rc, MFA_CUSTOMER, {}),
    ("recovery codes actorless", "POST", rc, MFA_ACTORLESS, {}),
    ("recovery codes bad token", "POST", rc, {"authorization": "Bearer nope"}, {}),
    ("recovery codes query", "POST", rc + "?x=1", MFA, {}),
    # Verifying and disabling a factor
    ("factor verify unknown", "POST", fa + "/mfa_missing/verify", MFA, {"code": "123456"}),
    ("factor verify no code", "POST", fa + "/mfa_missing/verify", MFA, {}),
    ("factor verify empty code", "POST", fa + "/mfa_missing/verify", MFA, {"code": ""}),
    ("factor verify number code", "POST", fa + "/mfa_missing/verify", MFA, {"code": 123}),
    ("factor verify bool code", "POST", fa + "/mfa_missing/verify", MFA, {"code": True}),
    ("factor verify object code", "POST", fa + "/mfa_missing/verify", MFA, {"code": {}}),
    ("factor verify no token", "POST", fa + "/mfa_missing/verify", {}, {"code": "1"}),
    ("factor verify mfa pending", "POST", fa + "/mfa_missing/verify", MFA_PENDING, {"code": "1"}),
    ("factor verify escaped id", "POST", fa + "/mfa%20x/verify", MFA, {"code": "1"}),
    ("factor disable unknown", "DELETE", fa + "/mfa_missing", MFA, {}),
    ("factor disable no body", "DELETE", fa + "/mfa_missing", MFA, None),
    ("factor disable code", "DELETE", fa + "/mfa_missing", MFA, {"method": "totp", "code": "123456"}),
    ("factor disable empty method and code", "DELETE", fa + "/mfa_missing", MFA, {"method": "", "code": ""}),
    ("factor disable no token", "DELETE", fa + "/mfa_missing", {}, None),
    # Challenges
    ("challenge verify unknown", "POST", ch, MFA, {"method": "totp", "code": "123456"}),
    ("challenge verify no fields", "POST", ch, MFA, {}),
    ("challenge verify mfa pending", "POST", ch, MFA_PENDING, {"method": "totp", "code": "1"}),
    ("challenge verify customer", "POST", ch, MFA_CUSTOMER, {"method": "recovery_code", "code": "1"}),
    ("challenge verify no token", "POST", ch, {}, {"method": "totp", "code": "1"}),
    # Enrolling a factor
    ("factor create totp", "POST", fa, MFA, {"provider": "totp", "label": "Laptop"}),
    ("factor create totp issuer", "POST", fa, MFA, {"provider": "totp", "issuer": "Shop", "metadata": {"a": 1}}),
    ("factor create recovery code", "POST", fa, MFA, {"provider": "recovery_code"}),
    ("factor create unknown provider", "POST", fa, MFA, {"provider": "sms"}),
    ("factor create no provider", "POST", fa, MFA, {}),
    ("factor create label number", "POST", fa, MFA, {"provider": "totp", "label": 1}),
    ("factor create unknown identity", "POST", fa, MFA_NO_IDENTITY, {"provider": "totp"}),
    ("factor create customer", "POST", fa, MFA_CUSTOMER, {"provider": "totp"}),
    ("factor create mfa pending", "POST", fa, MFA_PENDING, {"provider": "totp"}),
    ("factors after", "GET", fa, MFA, None),
    # Medusa Cloud auth
    ("cloud auth", "GET", "/cloud/auth", {}, None),
    ("cloud auth query", "GET", "/cloud/auth?x=1", {}, None),
    ("cloud users registered", "POST", "/cloud/auth/users", MFA, None),
    ("cloud users no email", "POST", "/cloud/auth/users", MFA_ACTORLESS, None),
    ("cloud users not cloud", "POST", "/cloud/auth/users", MFA_EMAIL, {}),
    ("cloud users no token", "POST", "/cloud/auth/users", {}, None),
    ("cloud users customer", "POST", "/cloud/auth/users", MFA_CUSTOMER, None),
    ("cloud users mfa pending", "POST", "/cloud/auth/users", MFA_PENDING, None),
    # Uploads and imports without a file
    ("upload json", "POST", "/admin/uploads", MFA, {}),
    ("upload no body", "POST", "/admin/uploads", MFA, None),
    ("upload no token", "POST", "/admin/uploads", {}, {}),
    ("upload query", "POST", "/admin/uploads?fields=id", MFA, {}),
    ("presigned bad type", "POST", "/admin/uploads/presigned-urls", MFA,
     {"originalname": "a.png", "mime_type": "png", "size": 10}),
    ("presigned no fields", "POST", "/admin/uploads/presigned-urls", MFA, {}),
    ("presigned size string", "POST", "/admin/uploads/presigned-urls", MFA,
     {"originalname": "a.png", "mime_type": "image/png", "size": "10"}),
    ("presigned bad access", "POST", "/admin/uploads/presigned-urls", MFA,
     {"originalname": "a.png", "mime_type": "image/png", "size": 10, "access": "secret"}),
    ("presigned bad type private", "POST", "/admin/uploads/presigned-urls", MFA,
     {"originalname": "a", "mime_type": "nope", "size": 1, "access": "private"}),
    ("product import json", "POST", "/admin/products/import", MFA, {}),
    ("product import no body", "POST", "/admin/products/import", MFA, None),
    ("product imports no fields", "POST", "/admin/products/imports", MFA, {}),
    ("product imports types", "POST", "/admin/products/imports", MFA,
     {"file_key": 1, "originalname": "p.csv", "extension": "csv", "size": "1", "mime_type": "text/csv"}),
    ("product imports confirm unknown", "POST", "/admin/products/imports/tx_missing/confirm", MFA, None),
    ("product import confirm unknown", "POST", "/admin/products/import/tx_missing/confirm", MFA, None),
    # Exports: only refusals (a started export answers a new transaction id)
    ("customer export bad format", "POST", "/admin/customers/export", MFA, {"format": "xml"}),
    ("customer export unknown key", "POST", "/admin/customers/export", MFA, {"x": 1}),
    ("customer export no token", "POST", "/admin/customers/export", {}, {}),
    ("product export bad limit", "POST", "/admin/products/export?limit=x", MFA, None),
    ("order export bad limit", "POST", "/admin/orders/export?limit=x", MFA, None),
    ("inventory export bad limit", "POST", "/admin/inventory-items/export?limit=x", MFA, None),
    # The payment webhook for providers that are not configured
    ("payment hook unknown provider", "POST", "/hooks/payment/stripe", {}, {"type": "payment_intent.succeeded"}),
    ("payment hook unknown prefixed", "POST", "/hooks/payment/pp_stripe_stripe", {}, None),
    ("payment hook escaped provider", "POST", "/hooks/payment/pp%20x", {}, {}),
])

# --- Batch 7: the order change core (rust/app/src/order_changes.rs) ----------------------------
# Beginning a claim on the fixture's order (Rust writes the claim and its change and answers the
# order as `retrieveOrder` reads it), the preview with the claim's change, and what goes to
# Medusa: a second begin while the claim is open (Medusa writes the exchange or return, then
# refuses), a query string. The claim's items, exchanges and returns begun and canceled are in
# scenarios/order-changes-core.json, on an order made there (cases cannot carry the ids).
# Named zzzzzzzzz- to record after every other file; it leaves the claim open.
write("zzzzzzzzz-order-core.jsonl", [
    ("preview before", "GET", "/admin/orders/${ORDER}/preview", ORDERS_ADMIN, None),
    ("begin claim", "POST", "/admin/claims", ORDERS_ADMIN,
     {"type": "replace", "order_id": "${ORDER}", "description": "core", "internal_note": "n", "metadata": {"k": "v"}}),
    ("preview with the claim", "GET", "/admin/orders/${ORDER}/preview", ORDERS_ADMIN, None),
    ("begin claim query with a change in progress", "POST", "/admin/claims?fields=id", ORDERS_ADMIN, {"type": "refund", "order_id": "${ORDER}"}),
    ("begin exchange with a change in progress", "POST", "/admin/exchanges", ORDERS_ADMIN, {"order_id": "${ORDER}"}),
    ("begin return with a change in progress", "POST", "/admin/returns", ORDERS_ADMIN, {"order_id": "${ORDER}"}),
    ("preview at the end", "GET", "/admin/orders/${ORDER}/preview", ORDERS_ADMIN, None),
])

# --- Batch 7: money on orders ------------------------------------------------------------------
# Credit lines, refunds, cancel and the refusals of the capture, the order's payment collections
# and the session authorization (rust/app/src/admin/order_money.rs). Named zzzzzzzzz- to record
# after every other file (one reset for all): the fixture's ORDER, PAYMENT and COLLECTION are read
# in whatever state the files before leave them, so only what Medusa refuses before writing
# whatever that state is: the validators' 400s, unknown query keys, missing ids. Every write Rust
# answers is chained on orders made during the run in scenarios/order-money.json.
MONEY_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
mp = "/admin/payments/${PAYMENT}"
mc = "/admin/payment-collections/${COLLECTION}"
write("zzzzzzzzz-order-money.jsonl", [
    ("capture negative", "POST", mp + "/capture", MONEY_ADMIN, {"amount": -2}),
    ("capture null", "POST", mp + "/capture", MONEY_ADMIN, {"amount": None}),
    ("capture two issues", "POST", mp + "/capture?fields=id", MONEY_ADMIN, {"amount": "1", "x": 1}),
    ("capture two unknown query keys", "POST", mp + "/capture?limit=1&offset=2", MONEY_ADMIN, {}),
    ("capture missing payment", "POST", "/admin/payments/pay_missing/capture", MONEY_ADMIN, {"amount": 1}),
    ("capture a list body", "POST", mp + "/capture", MONEY_ADMIN, [1]),
    ("refund a string", "POST", mp + "/refund", MONEY_ADMIN, {"amount": "3"}),
    ("refund a number note", "POST", mp + "/refund", MONEY_ADMIN, {"amount": 1, "note": 5}),
    ("refund unknown query", "POST", mp + "/refund?order=id", MONEY_ADMIN, {"amount": 1}),
    ("refund idempotency key", "POST", mp + "/refund", MONEY_ADMIN, {"amount": 1, "idempotency_key": ""}),
    ("refund missing payment no amount", "POST", "/admin/payments/pay_missing/refund", MONEY_ADMIN, {}),
    ("credit line null amount", "POST", "/admin/orders/${ORDER}/credit-lines", MONEY_ADMIN,
     {"amount": None, "reference": "manual", "reference_id": "x"}),
    ("credit line numbers as strings", "POST", "/admin/orders/${ORDER}/credit-lines", MONEY_ADMIN,
     {"amount": 1, "reference": 1, "reference_id": 2}),
    ("credit line unknown key", "POST", "/admin/orders/order_missing/credit-lines", MONEY_ADMIN,
     {"amount": 1, "reference": "manual", "reference_id": "x", "note": "x"}),
    ("credit line list metadata", "POST", "/admin/orders/order_missing/credit-lines", MONEY_ADMIN,
     {"amount": 1, "reference": "manual", "reference_id": "x", "metadata": [1]}),
    ("credit line missing order with fields", "POST", "/admin/orders/order_missing/credit-lines?fields=id",
     MONEY_ADMIN, {"amount": 1, "reference": "manual", "reference_id": "x", "metadata": {"a": 1}}),
    ("credit line unknown query", "POST", "/admin/orders/order_missing/credit-lines?limit=1", MONEY_ADMIN,
     {"amount": 1, "reference": "manual", "reference_id": "x"}),
    ("cancel a missing order with an empty body", "POST", "/admin/orders/order_missing/cancel", MONEY_ADMIN, {}),
    ("collection empty body", "POST", "/admin/payment-collections", MONEY_ADMIN, {}),
    ("collection string amount", "POST", "/admin/payment-collections", MONEY_ADMIN,
     {"order_id": "${ORDER}", "amount": "3"}),
    ("collection missing order with fields", "POST", "/admin/payment-collections?fields=id", MONEY_ADMIN,
     {"order_id": "order_missing", "amount": 3}),
    ("session no provider", "POST", mc + "/payment-sessions", MONEY_ADMIN, {}),
    ("session list data", "POST", mc + "/payment-sessions", MONEY_ADMIN,
     {"provider_id": "pp_system_default", "data": [1]}),
    ("session unknown key", "POST", "/admin/payment-collections/pay_col_missing/payment-sessions",
     MONEY_ADMIN, {"provider_id": "pp_system_default", "x": 1}),
    ("mark missing collection", "POST", "/admin/payment-collections/pay_col_missing/mark-as-paid",
     MONEY_ADMIN, {"order_id": "${ORDER}"}),
    ("mark unknown key", "POST", mc + "/mark-as-paid", MONEY_ADMIN, {"order_id": "${ORDER}", "x": 1}),
    ("mark number provider", "POST", mc + "/mark-as-paid", MONEY_ADMIN,
     {"order_id": "${ORDER}", "provider_id": 1}),
    ("delete collection with a query", "DELETE", "/admin/payment-collections/pay_col_missing?fields=id",
     MONEY_ADMIN, None),
    ("authorize unknown key", "POST", "/admin/orders/${ORDER}/payment-sessions/authorize", MONEY_ADMIN,
     {"payment_session_id": "payses_missing", "x": 1}),
    ("authorize number session", "POST", "/admin/orders/${ORDER}/payment-sessions/authorize", MONEY_ADMIN,
     {"payment_session_id": 1}),
    ("authorize unknown query", "POST", "/admin/orders/${ORDER}/payment-sessions/authorize?limit=1",
     MONEY_ADMIN, {"payment_session_id": "payses_missing"}),
])

# Draft orders in full and the order update (rust/app/src/admin/drafts.rs, draft_order_writes.rs,
# draft_orders.rs, order_lifecycle.rs): the zod 400s of every draft order body (nested addresses,
# item lists and their refinement, several issues at once), the refusals with a `fields` query,
# the read and delete refusals, and POST /admin/orders/:id's refusals (missing order, a country
# that changes, an email with no `@`). Each case refuses before writing, so it does not depend on
# what the files before leave. A draft's id is made during the run: the successes (update,
# conversion) are chained in scenarios/drafts-full.json. Named zzzzzzzzz- to record last.
DRAFTS_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
fd = "/admin/draft-orders"
fdo = fd + "/${ORDER}"
fdm = fd + "/order_missing"
fo = "/admin/orders/${ORDER}"
fom = "/admin/orders/order_missing"
write("zzzzzzzzz-drafts.jsonl", [
    ("update unknown address key", "POST", fdm, DRAFTS_ADMIN, {"shipping_address": {"city": "Lima", "zip": "1"}}),
    ("update several issues", "POST", fdm, DRAFTS_ADMIN,
     {"email": 1, "billing_address": {"city": 2}, "status": "x"}),
    ("update four issues", "POST", fdm, DRAFTS_ADMIN,
     {"email": 1, "customer_id": 2, "sales_channel_id": 3, "locale": 4}),
    ("update address missing fields", "POST", fdm + "?fields=id,email", DRAFTS_ADMIN,
     {"shipping_address": {"city": "Lima", "country_code": "pe"}}),
    ("update address not a draft", "POST", fdo, DRAFTS_ADMIN, {"billing_address": {"first_name": None}}),
    ("update metadata not an object", "POST", fdm, DRAFTS_ADMIN, {"metadata": 1}),
    ("update missing fields only", "POST", fdm + "?fields=id", DRAFTS_ADMIN, {"metadata": {"a": 1}}),
    ("update bad body with a query", "POST", fdm + "?x=1", DRAFTS_ADMIN, {"email": 5}),
    ("convert not a draft fields", "POST", fdo + "/convert-to-order?fields=id,status", DRAFTS_ADMIN, None),
    ("add items paths", "POST", fdm + "/edit/items", DRAFTS_ADMIN,
     {"items": [{"title": "a"}, {"title": 1, "quantity": 1}]}),
    ("add items empty title", "POST", fdm + "/edit/items", DRAFTS_ADMIN, {"items": [{"title": "", "quantity": 1}]}),
    ("add items valid missing", "POST", fdm + "/edit/items", DRAFTS_ADMIN,
     {"items": [{"variant_id": "${VARIANT}", "quantity": 1, "allow_backorder": True}]}),
    ("add items no items", "POST", fdm + "/edit/items", DRAFTS_ADMIN, {}),
    ("item action quantity string", "POST", fdm + "/edit/items/ordchact_missing", DRAFTS_ADMIN, {"quantity": "2"}),
    ("item update unknown key", "POST", fdo + "/edit/items/item/ordli_missing", DRAFTS_ADMIN,
     {"quantity": 1, "price": 2}),
    ("promotions code not a string", "POST", fdm + "/edit/promotions", DRAFTS_ADMIN, {"promo_codes": [1]}),
    ("promotions remove unknown key", "DELETE", fdm + "/edit/promotions", DRAFTS_ADMIN,
     {"promo_codes": ["X"], "x": True}),
    ("shipping add amount string", "POST", fdm + "/edit/shipping-methods", DRAFTS_ADMIN,
     {"shipping_option_id": "so_missing", "custom_amount": "2"}),
    ("shipping add metadata null", "POST", fdm + "/edit/shipping-methods", DRAFTS_ADMIN,
     {"shipping_option_id": "so_missing", "metadata": None}),
    ("shipping action amount string", "POST", fdm + "/edit/shipping-methods/ordchact_missing", DRAFTS_ADMIN,
     {"shipping_option_id": "so_missing", "custom_amount": "x"}),
    ("shipping method unknown key", "POST", fdo + "/edit/shipping-methods/method/ordsm_missing", DRAFTS_ADMIN,
     {"amount": 1}),
    ("read draft unknown key", "GET", fdm + "?offset=1", DRAFTS_ADMIN, None),
    ("read order not a draft fields", "GET", fdo + "?fields=id,email", DRAFTS_ADMIN, None),
    ("delete order not a draft query", "DELETE", fdo + "?x=1", DRAFTS_ADMIN, None),
    ("delete missing again", "DELETE", fdm, DRAFTS_ADMIN, None),
    # POST /admin/orders/:id
    ("order update unknown address key", "POST", fo, DRAFTS_ADMIN, {"shipping_address": {"zip": "1"}}),
    ("order update email number", "POST", fo, DRAFTS_ADMIN, {"email": 5}),
    ("order update locale number", "POST", fo, DRAFTS_ADMIN, {"locale": 1}),
    ("order update missing fields", "POST", fom + "?fields=id", DRAFTS_ADMIN, {"email": "zz-dr-1@example.com"}),
    ("order update billing country", "POST", fo, DRAFTS_ADMIN, {"billing_address": {"country_code": "fr"}}),
    ("order update same country", "POST", fo + "?fields=id", DRAFTS_ADMIN,
     {"shipping_address": {"country_code": "de"}, "email": "nope"}),
    ("order update not an email", "POST", fo, DRAFTS_ADMIN, {"email": "still nope"}),
    ("order update doubtful email", "POST", fo, DRAFTS_ADMIN, {"email": "a@b"}),
    ("order update version query", "POST", fom + "?version=1", DRAFTS_ADMIN, {"email": "zz-dr-2@example.com"}),
    ("order archive missing fields", "POST", fom + "/archive?fields=id", DRAFTS_ADMIN, None),
    ("order complete missing additional data", "POST", fom + "/complete", DRAFTS_ADMIN,
     {"additional_data": {"a": 1}}),
    ("order complete unknown key missing", "POST", fom + "/complete", DRAFTS_ADMIN, {"x": 1}),
])

# --- Batch 7: the refusals of the store cart routes (rust/app/src/store/cart_depth.rs) ---------
# What Medusa answers when a cart write fails before anything is written: no publishable key, the
# zod 400s of each body and query, a missing or completed cart, a missing line item, a variant
# that is missing, unpublished or out of stock, a shipping option or promotion code that does not
# exist, payment sessions. Named zzzzzzzzz- to record after every other file. Nothing here writes
# but "create malformed token" (a new cart no other case reads); the fixture carts are only read.
# Writes and the refusals on carts of its own are chained in scenarios/cart-depth.json.
V["ITEM_DONE"] = first("cart_line_item", f"cart_id = '{V['CART_DONE']}'")
V["COLLECTION_DONE"] = sql(f"select payment_collection_id from cart_payment_collection where cart_id = '{V['CART_DONE']}' and deleted_at is null order by id limit 1")
V["SESSION_OF_DONE"] = first("payment_session", f"payment_collection_id = '{V['COLLECTION_DONE']}'")
depth_add = "/store/carts/${CART_EMPTY}/line-items"
depth_missing = {**KEY, "authorization": "Bearer " + jwt({
    "actor_id": "cus_zz_missing", "actor_type": "customer", "auth_identity_id": "authid_none",
    "auth_provider": "emailpass", "mfa_enabled": False, "mfa_challenge_completed_at": None,
    "app_metadata": {"customer_id": "cus_zz_missing"}, "user_metadata": {}, "iat": 1796400000,
    "exp": 4102444800,
})}
depth_nope = {**KEY, "authorization": "Bearer nope"}
write("zzzzzzzzz-cart-depth.jsonl", [
    # No publishable key, on every route
    ("add no key", "POST", depth_add, {}, {"variant_id": "${VARIANT}", "quantity": 1}),
    ("create no key", "POST", "/store/carts", {}, {"region_id": "${REGION}"}),
    ("delete item no key", "DELETE", "/store/carts/${CART_EMPTY}/line-items/cali_zz_missing", {}, None),
    ("complete no key", "POST", "/store/carts/${CART_DONE}/complete", {}, None),
    ("update no key", "POST", "/store/carts/${CART_EMPTY}", {}, {"metadata": {"a": "b"}}),
    ("session no key", "POST", "/store/payment-collections/${COLLECTION_DONE}/payment-sessions", {},
     {"provider_id": "pp_system_default"}),
    # Adding a line item
    ("add missing cart", "POST", "/store/carts/cart_zz_missing/line-items", KEY,
     {"variant_id": "${VARIANT}", "quantity": 1}),
    ("add completed cart", "POST", "/store/carts/${CART_DONE}/line-items", KEY,
     {"variant_id": "${VARIANT}", "quantity": 1}),
    ("add completed cart missing variant", "POST", "/store/carts/${CART_DONE}/line-items", KEY,
     {"variant_id": "variant_zz_missing", "quantity": 1}),
    ("add draft variant", "POST", depth_add, KEY, {"variant_id": "${VARIANT_DRAFT}", "quantity": 1}),
    ("add missing variant", "POST", depth_add, KEY, {"variant_id": "variant_zz_missing", "quantity": 2}),
    ("add missing variant logged in", "POST", depth_add, AUTH, {"variant_id": "variant_zz_missing", "quantity": 2}),
    ("add too many", "POST", depth_add, KEY, {"variant_id": "${VARIANT}", "quantity": 9000000}),
    ("add negative", "POST", depth_add, KEY, {"variant_id": "${VARIANT}", "quantity": -2}),
    ("add quantity string", "POST", depth_add, KEY, {"variant_id": "${VARIANT}", "quantity": "2"}),
    ("add no variant", "POST", depth_add, KEY, {"quantity": 1}),
    ("add unknown key", "POST", depth_add, KEY, {"variant_id": "${VARIANT}", "quantity": 1, "foo": 1}),
    ("add metadata string", "POST", depth_add, KEY, {"variant_id": "${VARIANT}", "quantity": 1, "metadata": "x"}),
    ("add empty body", "POST", depth_add, KEY, {}),
    ("add unknown query", "POST", depth_add + "?limit=1", KEY, {"variant_id": "${VARIANT}", "quantity": 1}),
    ("add malformed token missing variant", "POST", depth_add, depth_nope,
     {"variant_id": "variant_zz_missing", "quantity": 1}),
    # Updating and deleting a line item
    ("update item missing cart", "POST", "/store/carts/cart_zz_missing/line-items/${ITEM_DONE}", KEY, {"quantity": 2}),
    ("update item missing item", "POST", "/store/carts/${CART_EMPTY}/line-items/cali_zz_missing", KEY, {"quantity": 2}),
    ("update item of completed cart", "POST", "/store/carts/${CART_DONE}/line-items/${ITEM_DONE}", KEY, {"quantity": 2}),
    ("update missing item of completed cart", "POST", "/store/carts/${CART_DONE}/line-items/cali_zz_missing", KEY,
     {"quantity": 2}),
    ("update item negative", "POST", "/store/carts/${CART_EMPTY}/line-items/cali_zz_missing", KEY, {"quantity": -1}),
    ("update item empty body", "POST", "/store/carts/${CART_EMPTY}/line-items/cali_zz_missing", KEY, {}),
    ("update item null quantity", "POST", "/store/carts/${CART_EMPTY}/line-items/cali_zz_missing", KEY,
     {"quantity": None}),
    ("delete item missing", "DELETE", "/store/carts/${CART_EMPTY}/line-items/cali_zz_missing", KEY, None),
    ("delete item of other cart", "DELETE", "/store/carts/${CART_EMPTY}/line-items/${ITEM_DONE}", KEY, None),
    ("delete item missing cart", "DELETE", "/store/carts/cart_zz_missing/line-items/${ITEM_DONE}", KEY, None),
    ("delete item unknown query", "DELETE", "/store/carts/${CART_EMPTY}/line-items/cali_zz_missing?foo=1", KEY, None),
    # Updating the cart
    ("update missing cart", "POST", "/store/carts/cart_zz_missing", KEY, {"metadata": {"a": "b"}}),
    ("update completed cart", "POST", "/store/carts/${CART_DONE}", KEY, {"metadata": {"a": "b"}}),
    ("update bad email", "POST", "/store/carts/${CART_EMPTY}", KEY, {"email": "nope"}),
    ("update unknown key", "POST", "/store/carts/${CART_EMPTY}", KEY, {"bar": 1}),
    ("update null address", "POST", "/store/carts/${CART_EMPTY}", KEY, {"billing_address": None}),
    ("update region number", "POST", "/store/carts/${CART_EMPTY}", KEY, {"region_id": 5}),
    ("update metadata string", "POST", "/store/carts/${CART_EMPTY}", KEY, {"metadata": "x"}),
    ("update completed cart address", "POST", "/store/carts/${CART_DONE}", KEY,
     {"shipping_address": {"country_code": "zz"}}),
    ("update missing cart address id", "POST", "/store/carts/cart_zz_missing", KEY,
     {"shipping_address": {"id": "caaddr_zz_missing"}}),
    # Transferring the cart to a customer
    ("transfer no token", "POST", "/store/carts/${CART_EMPTY}/customer", KEY, {}),
    ("transfer malformed token", "POST", "/store/carts/${CART_EMPTY}/customer", depth_nope, {}),
    ("transfer unknown key", "POST", "/store/carts/${CART_EMPTY}/customer", AUTH, {"foo": 1}),
    ("transfer missing cart", "POST", "/store/carts/cart_zz_missing/customer", AUTH, {}),
    ("transfer missing customer", "POST", "/store/carts/${CART_DONE}/customer", depth_missing, {}),
    # Taxes
    ("taxes missing cart", "POST", "/store/carts/cart_zz_missing/taxes", KEY, None),
    ("taxes completed cart", "POST", "/store/carts/${CART_DONE}/taxes", KEY, None),
    ("taxes unknown key", "POST", "/store/carts/${CART_DONE}/taxes", KEY, {"bar": 1}),
    ("taxes fields number", "POST", "/store/carts/${CART_DONE}/taxes", KEY, {"fields": 1}),
    ("taxes unknown query", "POST", "/store/carts/${CART_DONE}/taxes?expand=items", KEY, None),
    # Shipping methods
    ("method missing cart", "POST", "/store/carts/cart_zz_missing/shipping-methods", KEY, {"option_id": "so_zz_missing"}),
    ("method completed cart", "POST", "/store/carts/${CART_DONE}/shipping-methods", KEY, {"option_id": "so_zz_missing"}),
    ("method empty body", "POST", "/store/carts/${CART_DONE}/shipping-methods", KEY, {}),
    ("method unknown option", "POST", "/store/carts/${CART_EMPTY}/shipping-methods", KEY, {"option_id": "so_zz_missing"}),
    ("method unknown option in a list", "POST", "/store/carts/${CART_EMPTY}/shipping-methods", KEY,
     [{"option_id": "so_zz_missing"}]),
    # Promotions
    ("promotion missing cart", "POST", "/store/carts/cart_zz_missing/promotions", KEY, {"promo_codes": ["X"]}),
    ("promotion remove missing cart", "DELETE", "/store/carts/cart_zz_missing/promotions", KEY,
     {"promo_codes": ["X"]}),
    ("promotion completed cart", "POST", "/store/carts/${CART_DONE}/promotions", KEY, {"promo_codes": ["X"]}),
    ("promotion remove completed cart", "DELETE", "/store/carts/${CART_DONE}/promotions", KEY,
     {"promo_codes": ["X"]}),
    ("promotion unknown code", "POST", "/store/carts/${CART_EMPTY}/promotions", KEY, {"promo_codes": ["ZZ-NOPE"]}),
    ("promotion codes number", "POST", "/store/carts/${CART_EMPTY}/promotions", KEY, {"promo_codes": 3}),
    ("promotion unknown query", "POST", "/store/carts/${CART_EMPTY}/promotions?limit=1", KEY, {"promo_codes": ["X"]}),
    # Completing
    ("complete missing cart", "POST", "/store/carts/cart_zz_missing/complete", KEY, None),
    ("complete missing cart logged in", "POST", "/store/carts/cart_zz_missing/complete?fields=id", AUTH, None),
    ("complete unknown query", "POST", "/store/carts/cart_zz_missing/complete?foo=1", KEY, None),
    # Payment collections and sessions
    ("collection missing cart", "POST", "/store/payment-collections", KEY, {"cart_id": "cart_zz_missing"}),
    ("collection no cart", "POST", "/store/payment-collections", KEY, {}),
    ("collection cart number", "POST", "/store/payment-collections", KEY, {"cart_id": 7}),
    ("collection extra key", "POST", "/store/payment-collections", KEY, {"cart_id": "cart_zz_missing", "x": 1}),
    ("collection of completed cart logged in", "POST", "/store/payment-collections?fields=id", AUTH,
     {"cart_id": "${CART_DONE}"}),
    ("session missing collection", "POST", "/store/payment-collections/pay_col_zz_missing/payment-sessions", KEY,
     {"provider_id": "pp_system_default"}),
    ("session no provider", "POST", "/store/payment-collections/${COLLECTION_DONE}/payment-sessions", KEY, {}),
    ("session data string", "POST", "/store/payment-collections/${COLLECTION_DONE}/payment-sessions", KEY,
     {"provider_id": "pp_system_default", "data": "x"}),
    ("session on completed cart", "POST", "/store/payment-collections/${COLLECTION_DONE}/payment-sessions", KEY,
     {"provider_id": "pp_system_default"}),
    ("session on completed cart logged in", "POST",
     "/store/payment-collections/${COLLECTION_DONE}/payment-sessions", AUTH, {"provider_id": "pp_system_default"}),
    ("session update no client data", "POST",
     "/store/payment-collections/${COLLECTION_DONE}/payment-sessions/${SESSION_OF_DONE}", KEY, {}),
    ("session update logged in", "POST",
     "/store/payment-collections/${COLLECTION_DONE}/payment-sessions/${SESSION_OF_DONE}", AUTH, {"client_data": {}}),
    # Creating a cart
    ("create draft variant", "POST", "/store/carts", KEY,
     {"region_id": "${REGION}", "items": [{"variant_id": "${VARIANT_DRAFT}", "quantity": 1}]}),
    ("create missing variants", "POST", "/store/carts", KEY,
     {"region_id": "${REGION}", "items": [{"variant_id": "variant_zz_a", "quantity": 1},
                                          {"variant_id": "${VARIANT_WRAP}", "quantity": 1},
                                          {"variant_id": "variant_zz_b", "quantity": 1}]}),
    ("create negative quantity", "POST", "/store/carts", KEY,
     {"region_id": "${REGION}", "items": [{"variant_id": "${VARIANT}", "quantity": -1}]}),
    ("create too many", "POST", "/store/carts", KEY,
     {"region_id": "${REGION}", "items": [{"variant_id": "${VARIANT}", "quantity": 9000000}]}),
    ("create missing customer", "POST", "/store/carts", depth_missing, {"region_id": "${REGION}"}),
    ("create unknown key", "POST", "/store/carts", KEY, {"region_id": "${REGION}", "foo": 1}),
    ("create malformed token", "POST", "/store/carts?fields=id,email,customer_id", depth_nope,
     {"region_id": "${REGION}"}),
])

# List filters (rust/app/src/query_filters.rs): the filters, `q`, `order`, `limit=0`,
# `with_deleted` and `fields=*` of admin and store lists, as their validators take them, and what
# Rust leaves to Medusa (a value of another shape, an operator not taken, a filter through a
# relation). Named zzzzzzzzz- to record after every other file. Nothing here writes; the filters
# pick rows of the fixture (ids, emails, codes), so rows other files create do not change them.
LF_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
V["LF_BUYER"] = sql(f"select customer_id from \"order\" where id = '{V['ORDER']}'")
V["LF_ITEM"] = sql(f"select id from order_item where order_id = '{V['ORDER']}' and deleted_at is null order by id limit 1")
V["LF_SHIRT"] = sql("select id from product where handle = 't-shirt'")
V["LF_SKU1"] = sql(f"select sku from product_variant where product_id = '{V['LF_SHIRT']}' and deleted_at is null order by id limit 1")
V["LF_SKU2"] = sql(f"select sku from product_variant where product_id = '{V['LF_SHIRT']}' and deleted_at is null order by id offset 1 limit 1")
V["LF_TAX_REGION"] = sql("select tax_region_id from tax_rate where code = 'IT-VAT'")
LF_BUYER = {**KEY, "authorization": "Bearer " + jwt({
    "actor_id": V["LF_BUYER"], "actor_type": "customer", "auth_identity_id": "authid_none",
    "auth_provider": "emailpass", "mfa_enabled": False, "mfa_challenge_completed_at": None,
    "app_metadata": {"customer_id": V["LF_BUYER"]}, "user_metadata": {}, "iat": 1796400000,
    "exp": 4102444800,
})}
lc = "/admin/customers"
write("zzzzzzzzz-list-filters.jsonl", [
    # Customers: every shape of the validator
    ("customers email", "GET", lc + "?email=ana@example.com&fields=id,email", LF_ADMIN, None),
    ("customers email list", "GET", lc + "?email[]=ana@example.com&email[]=buyer@example.com&fields=id,email", LF_ADMIN, None),
    ("customers q two words", "GET", lc + "?q=ana+paz&fields=id,first_name", LF_ADMIN, None),
    ("customers q empty", "GET", lc + "?q=&email=ana@example.com&fields=id", LF_ADMIN, None),
    ("customers id in", "GET", lc + "?id[$in][]=${CUSTOMER}&fields=id", LF_ADMIN, None),
    ("customers id nin", "GET", lc + "?id[$nin][]=${CUSTOMER}&email=buyer@example.com&fields=id", LF_ADMIN, None),
    ("customers id like", "GET", lc + "?id[$like]=cus_%25&email=ana@example.com&fields=id", LF_ADMIN, None),
    ("customers id eq", "GET", lc + "?id[$eq]=${CUSTOMER}&fields=id", LF_ADMIN, None),
    ("customers id ne", "GET", lc + "?id[$ne]=${CUSTOMER}&email=ana@example.com&fields=id", LF_ADMIN, None),
    ("customers has account", "GET", lc + "?has_account=true&email=ana@example.com&fields=id,has_account", LF_ADMIN, None),
    ("customers created after", "GET", lc + "?created_at[$gt]=2000-01-01T00:00:00Z&email=ana@example.com&fields=id", LF_ADMIN, None),
    ("customers created before", "GET", lc + "?created_at[$lte]=2000-01-01&fields=id", LF_ADMIN, None),
    ("customers with deleted false", "GET", lc + "?with_deleted=false&email=ana@example.com&fields=id", LF_ADMIN, None),
    ("customers limit zero filtered", "GET", lc + "?limit=0&email=ana@example.com", LF_ADMIN, None),
    ("customers star filtered", "GET", lc + "?fields=*&email=ana@example.com", LF_ADMIN, None),
    ("customers order email filtered", "GET", lc + "?order=-email&email[]=ana@example.com&email[]=buyer@example.com&fields=email", LF_ADMIN, None),
    ("customers has account bad", "GET", lc + "?has_account=yes", LF_ADMIN, None),
    ("customers email operator", "GET", lc + "?email[$like]=ana%25", LF_ADMIN, None),
    ("customers id regexp", "GET", lc + "?id[$re]=cus", LF_ADMIN, None),
    ("customers bad date", "GET", lc + "?created_at[$lt]=not-a-date", LF_ADMIN, None),
    ("customers groups", "GET", lc + "?groups=cusgroup_missing", LF_ADMIN, None),
    ("customers and", "GET", lc + "?$and[0][email]=ana@example.com", LF_ADMIN, None),
    ("customers with deleted bad", "GET", lc + "?with_deleted=yes", LF_ADMIN, None),
    ("customers indexed array", "GET", lc + "?email[0]=ana@example.com", LF_ADMIN, None),
    # Users
    ("users first name none", "GET", "/admin/users?first_name=nobody&fields=id", LF_ADMIN, None),
    ("users q upper case", "GET", "/admin/users?q=ADMIN@EXAMPLE&fields=id,email", LF_ADMIN, None),
    ("users id list", "GET", "/admin/users?id[]=${USER}&fields=id", LF_ADMIN, None),
    ("users email list refused", "GET", "/admin/users?email[]=admin@example.com", LF_ADMIN, None),
    # Locales
    ("locales codes", "GET", "/admin/locales?code[]=en-US&code[]=es-ES&fields=code", LF_ADMIN, None),
    ("locales q two words", "GET", "/admin/locales?q=english+states&fields=code,name", LF_ADMIN, None),
    ("locales code ordered", "GET", "/admin/locales?code[]=en-US&code[]=es-ES&order=-code&fields=code", LF_ADMIN, None),
    ("locales q no match limit zero", "GET", "/admin/locales?q=zzz&limit=0", LF_ADMIN, None),
    # Tax rates
    ("tax rates default of region", "GET", "/admin/tax-rates?is_default=true&tax_region_id=${LF_TAX_REGION}&fields=id,code", LF_ADMIN, None),
    ("tax rates q ordered", "GET", "/admin/tax-rates?q=IT-&order=code&fields=id,code", LF_ADMIN, None),
    ("tax rates region list", "GET", "/admin/tax-rates?tax_region_id[]=${LF_TAX_REGION}&fields=code&order=-code", LF_ADMIN, None),
    ("tax rates default bad", "GET", "/admin/tax-rates?is_default=maybe", LF_ADMIN, None),
    # Product tags and options
    ("tags values", "GET", "/admin/product-tags?value[]=cotton&value[]=summer&fields=id,value", LF_ADMIN, None),
    ("tags q ordered", "GET", "/admin/product-tags?q=cot&order=-value&fields=value", LF_ADMIN, None),
    ("options title", "GET", "/admin/product-options?title=Color&fields=id,title", LF_ADMIN, None),
    ("options exclusive q", "GET", "/admin/product-options?is_exclusive=true&q=colo&fields=id,title", LF_ADMIN, None),
    ("options exclusive bad", "GET", "/admin/product-options?is_exclusive=1", LF_ADMIN, None),
    # Orders, draft orders, claims, payments, line items
    ("store orders statuses", "GET", "/store/orders?status[]=pending&status[]=completed&fields=id,status", LF_BUYER, None),
    ("store orders id", "GET", "/store/orders?id=${ORDER}&fields=id", LF_BUYER, None),
    ("store orders bad status", "GET", "/store/orders?status=bogus&fields=id", LF_BUYER, None),
    ("store orders q", "GET", "/store/orders?q=x", LF_BUYER, None),
    ("admin orders not canceled", "GET", "/admin/orders?status[$ne]=canceled&id=${ORDER}&fields=id,status", LF_ADMIN, None),
    ("admin orders of customer by display id", "GET", "/admin/orders?customer_id=${LF_BUYER}&id=${ORDER}&order=-display_id&fields=id,display_id", LF_ADMIN, None),
    ("admin orders sales channel", "GET", "/admin/orders?sales_channel_id[]=sc_missing", LF_ADMIN, None),
    ("drafts unknown region", "GET", "/admin/draft-orders?region_id=reg_missing&fields=id", LF_ADMIN, None),
    ("drafts sales channel list", "GET", "/admin/draft-orders?sales_channel_id[]=sc_missing&fields=id", LF_ADMIN, None),
    ("drafts sales channel string", "GET", "/admin/draft-orders?sales_channel_id=sc_missing", LF_ADMIN, None),
    ("claims unknown orders", "GET", "/admin/claims?order_id[]=order_missing&fields=id", LF_ADMIN, None),
    ("claims status", "GET", "/admin/claims?status=requested", LF_ADMIN, None),
    ("payments unknown session", "GET", "/admin/payments?payment_session_id=payses_missing&fields=id", LF_ADMIN, None),
    ("line items by id", "GET", "/admin/orders/${ORDER}/line-items?id[]=${LF_ITEM}&fields=id,item_id", LF_ADMIN, None),
    ("line items unknown version", "GET", "/admin/orders/${ORDER}/line-items?version=7", LF_ADMIN, None),
    ("line items bad version", "GET", "/admin/orders/${ORDER}/line-items?version=abc", LF_ADMIN, None),
    # Store variants, admin products, store product, shipping options, rule values
    ("variants skus", "GET", "/store/product-variants?fields=id,sku&sku[]=${LF_SKU1}&sku[]=${LF_SKU2}", KEY, None),
    ("variants of product by sku", "GET", "/store/product-variants?fields=id,sku&product_id=${LF_SHIRT}&manage_inventory=true&order=-sku&limit=3", KEY, None),
    ("variants backorder bad", "GET", "/store/product-variants?fields=id&allow_backorder=maybe", KEY, None),
    ("variants q", "GET", "/store/product-variants?fields=id&q=shirt", KEY, None),
    ("products statuses and handles", "GET", "/admin/products?status[]=published&status[]=draft&handle[]=t-shirt&handle[]=draft-cap&fields=id,status", LF_ADMIN, None),
    ("products ordered by handle", "GET", "/admin/products?fields=id,handle&handle[]=t-shirt&handle[]=shorts&handle[]=draft-cap&order=handle", LF_ADMIN, None),
    ("products status string", "GET", "/admin/products?status=published", LF_ADMIN, None),
    ("products status unknown", "GET", "/admin/products?status[]=gone", LF_ADMIN, None),
    ("products with deleted", "GET", "/admin/products?with_deleted=true&fields=id&handle=t-shirt", LF_ADMIN, None),
    ("store product offset", "GET", "/store/products/${LF_SHIRT}?offset=3&fields=id,title", KEY, None),
    ("store product bad limit", "GET", "/store/products/${LF_SHIRT}?limit=abc", KEY, None),
    ("shipping options added column", "GET", "/store/shipping-options?cart_id=${CART_READY}&fields=%2Bshipping_option_type_id&offset=2", KEY, None),
    ("shipping options plain field", "GET", "/store/shipping-options?cart_id=${CART_READY}&fields=name", KEY, None),
    ("rule values region q", "GET", "/admin/promotions/rule-value-options/rules/region?value[]=${REGION}&q=eur", LF_ADMIN, None),
    ("rule values currency q", "GET", "/admin/promotions/rule-value-options/rules/currency_code?q=eur", LF_ADMIN, None),
    ("rule values empty value", "GET", "/admin/promotions/rule-value-options/rules/region?value=", LF_ADMIN, None),
])

# Authentication answered in Rust (rust/app/src/auth_answers.rs, auth_routes.rs, auth_reset.rs,
# auth_session.rs): Medusa's `authenticate` refusals on admin, RBAC, store and auth routes, the
# tokens jsonwebtoken refuses or accepts (other HMAC algorithms, no `exp`, `nbf`), secret API keys
# as Basic, bodies the parsers refuse before authentication, and the login, registration and reset
# variants (other actor types and providers, bodies). Reads and refusals only (no known email is
# reset, no login changes anything): later files see nothing.
def jwt_alg(claims, alg, secret="supersecret", header=None):
    enc = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
    head = enc(json.dumps(header or {"alg": alg, "typ": "JWT"}, separators=(",", ":")).encode())
    body = enc((claims if isinstance(claims, str) else json.dumps(claims, separators=(",", ":"))).encode())
    digest = {"HS256": hashlib.sha256, "HS384": hashlib.sha384, "HS512": hashlib.sha512}.get(alg)
    sig = enc(hmac.new(secret.encode(), f"{head}.{body}".encode(), digest).digest()) if digest else ""
    return f"{head}.{body}.{sig}"


def write_raw(name, cases):
    """`write` that also takes a body sent as it is: `(content type, text)`."""
    seen = set()
    with open(os.path.join(ROOT, "rust/inputs", name), "w") as f:
        for i, (label, method, path, headers, body) in enumerate(cases):
            slug = re.sub(r"[^a-z0-9]+", "-", label.lower()).strip("-")[:60]
            case = f"{name.split('.')[0]}-{i + 1:03d}-{slug}"
            assert case not in seen
            seen.add(case)
            entry = {"name": case, "method": method, "path": fill(path), "headers": headers}
            if isinstance(body, tuple):
                entry["headers"] = {**headers, "content-type": body[0]}
                entry["body"] = body[1]
            elif body is not None:
                entry["headers"] = {**headers, "content-type": "application/json"}
                entry["body"] = fill(json.dumps(body))
            f.write(json.dumps(entry) + "\n")
    print(f"{name}: {len(cases)} requests")


def bearer(token):
    return {"authorization": f"Bearer {token}"}


def signed_cookie(sid, secret="supersecret"):
    sig = base64.b64encode(hmac.new(secret.encode(), sid.encode(), hashlib.sha256).digest()).decode().rstrip("=")
    return f"connect.sid=s:{sid}.{sig}"


A_NO_EXP = {k: v for k, v in admin_claims.items() if k != "exp"}
SECRET_OTHER = SECRET[:20] + ("0" if SECRET[20] != "0" else "1") + SECRET[21:]
customer_claims = {
    "actor_id": V["CUSTOMER"], "actor_type": "customer", "auth_identity_id": identity, "auth_provider": "emailpass",
    "mfa_enabled": False, "mfa_challenge_completed_at": None, "app_metadata": {"customer_id": V["CUSTOMER"]},
    "user_metadata": {}, "iat": 1796400000, "exp": 4102444800,
}
tags = "/admin/product-tags?fields=id,value"
write_raw("zzzzzzzzz-auth.jsonl", [
    # Admin: no credential, tokens jsonwebtoken refuses
    ("admin list no token", "GET", "/admin/products", {}, None),
    ("admin retrieve bad token", "GET", "/admin/products/prod_missing", bearer("nope"), None),
    ("admin delete no token", "DELETE", "/admin/products/prod_missing", {}, None),
    ("admin create no token", "POST", "/admin/product-tags", {}, {"value": "zzzzzzzzz-auth"}),
    ("admin create no token array body", "POST", "/admin/product-tags", {}, [1]),
    ("admin create no token text body", "POST", "/admin/product-tags", {}, ("text/plain", "hello")),
    ("admin create no token json charset", "POST", "/admin/product-tags", {},
     ("application/json; charset=utf-8", '{"value":"x"}')),
    ("admin create no token bad json", "POST", "/admin/product-tags", {}, ("application/json", "{nope")),
    ("admin create no token json number", "POST", "/admin/product-tags", {}, ("application/json", "1")),
    ("admin expired token", "GET", tags, bearer(jwt({**admin_claims, "exp": 1796400001})), None),
    ("admin other secret", "GET", tags, bearer(jwt(admin_claims, secret="other")), None),
    ("admin alg none", "GET", tags, bearer(jwt_alg(admin_claims, "none")), None),
    ("admin nbf future", "GET", tags, bearer(jwt({**admin_claims, "nbf": 4102444700})), None),
    ("admin exp string", "GET", tags, bearer(jwt({**admin_claims, "exp": "4102444800"})), None),
    ("admin payload string", "GET", tags, bearer(jwt_alg("hello", "HS256", header={"alg": "HS256"})), None),
    ("admin customer token", "GET", "/admin/orders", bearer(V["TOKEN"]), None),
    ("admin actorless token", "GET", tags, bearer(jwt({**admin_claims, "actor_id": ""})), None),
    ("admin mfa pending", "GET", tags, bearer(jwt({**admin_claims, "mfa_enabled": True})), None),
    ("admin bearer alone", "GET", tags, {"authorization": "Bearer"}, None),
    ("admin cookie without session", "GET", tags, {"cookie": "theme=dark"}, None),
    ("admin unknown route no token", "GET", "/admin/nope", {}, None),
    ("admin trailing slash no token", "GET", "/admin/products/", {}, None),
    ("rbac roles no token", "GET", "/rbac/roles", {}, None),
    # Admin: tokens and keys Medusa accepts (the routes then forward)
    ("admin hs384 token", "GET", tags, bearer(jwt_alg(admin_claims, "HS384")), None),
    ("admin token without exp", "GET", tags, bearer(jwt(A_NO_EXP)), None),
    ("admin mfa completed", "GET", tags,
     bearer(jwt({**admin_claims, "mfa_enabled": True, "mfa_challenge_completed_at": "2026-12-01T00:00:00.000Z"})), None),
    ("admin token extra word", "GET", tags, {"authorization": f"Bearer {jwt(admin_claims)} extra"}, None),
    ("admin secret key basic raw", "GET", tags, {"authorization": f"Basic {SECRET}"}, None),
    # Admin: secret keys refused
    ("admin secret key other", "GET", tags,
     {"authorization": "Basic " + base64.b64encode(f"{SECRET_OTHER}:".encode()).decode()}, None),
    ("admin secret key unknown raw", "GET", tags, {"authorization": "Basic sk_nope"}, None),
    ("admin basic user password", "GET", tags,
     {"authorization": "Basic " + base64.b64encode(b"admin@example.com:admin password 1").decode()}, None),
    ("admin secret key bearer lower case", "GET", tags, {"authorization": f"bearer {SECRET}"}, None),
    ("admin secret key bearer two spaces", "GET", tags, {"authorization": f"Bearer  {SECRET}"}, None),
    ("admin feature flags no token", "GET", "/admin/feature-flags", {}, None),
    # Store routes that need a customer
    ("store me no token", "GET", "/store/customers/me", KEY, None),
    ("store me no key", "GET", "/store/customers/me", {}, None),
    ("store me admin token", "GET", "/store/customers/me", {**KEY, **ADMIN}, None),
    ("store me mfa pending", "GET", "/store/customers/me",
     {**KEY, **bearer(jwt({**customer_claims, "mfa_enabled": True}))}, None),
    ("store address bad token", "GET", "/store/customers/me/addresses/addr_missing", {**KEY, **bearer("nope")}, None),
    ("store create customer no token", "POST", "/store/customers", KEY, {"email": "zzzzzzzzz-auth@example.com"}),
    ("store orders expired token", "GET", "/store/orders",
     {**KEY, **bearer(jwt({**customer_claims, "exp": 1796400001}))}, None),
    ("store cart customer no token", "POST", "/store/carts/cart_missing/customer", KEY, {}),
    ("store transfer request no token", "POST", "/store/orders/order_missing/transfer/request", KEY, {}),
    # Auth routes that authenticate
    ("session no token", "POST", "/auth/session", {}, None),
    ("session bad token", "POST", "/auth/session", bearer("nope"), None),
    ("refresh expired token", "POST", "/auth/token/refresh", bearer(jwt({**customer_claims, "exp": 1796400001})), None),
    ("session delete no cookie", "DELETE", "/auth/session", {}, None),
    ("session delete unsigned cookie", "DELETE", "/auth/session", {"cookie": "connect.sid=abc"}, None),
    ("session delete bad signature", "DELETE", "/auth/session", {"cookie": "connect.sid=s:abc.def"}, None),
    ("session delete unknown session", "DELETE", "/auth/session",
     {"cookie": signed_cookie("zzzzzzzzzAuthUnknownSession0000")}, None),
    ("mfa factors other secret", "GET", "/auth/mfa/factors", bearer(jwt(admin_claims, secret="other")), None),
    ("create user mfa pending", "POST", "/auth/emailpass/user", bearer(jwt({**admin_claims, "mfa_enabled": True})), {}),
    # Login and registration variants
    ("login no body", "POST", "/auth/customer/emailpass", {}, None),
    ("login email and extra key", "POST", "/auth/customer/emailpass", {}, {"email": "a@b.c", "remember": True}),
    ("login no email", "POST", "/auth/customer/emailpass", {}, {"password": "x"}),
    ("login other actor unknown email", "POST", "/auth/seller/emailpass", {},
     {"email": "nobody@example.com", "password": "x"}),
    ("login other actor wrong password", "POST", "/auth/seller/emailpass", {},
     {"email": "ana@example.com", "password": "x"}),
    ("login other actor", "POST", "/auth/seller/emailpass", {},
     {"email": "ana@example.com", "password": "correct horse battery"}),
    ("login other provider", "POST", "/auth/customer/github", {}, {"email": "a@b.c", "password": "x"}),
    ("login start other provider query", "GET", "/auth/customer/github?state=x", {}, None),
    ("login user other provider", "POST", "/auth/user/github", {}, {"email": "a@b.c", "password": "x"}),
    ("register other provider", "POST", "/auth/customer/github/register", {}, {"email": "a@b.c", "password": "x"}),
    ("register user other provider", "POST", "/auth/user/github/register", {}, {"email": "a@b.c", "password": "x"}),
    ("register other actor no password", "POST", "/auth/seller/emailpass/register", {}, {"email": "a@b.c"}),
    ("callback customer other provider", "POST", "/auth/customer/github/callback", {}, None),
    ("callback emailpass query", "POST", "/auth/customer/emailpass/callback?code=x", {}, None),
    # Password reset and update
    ("reset user other provider", "POST", "/auth/user/github/reset-password", {}, {"identifier": "a@b.c"}),
    ("reset other provider", "POST", "/auth/customer/github/reset-password", {}, {"identifier": "a@b.c"}),
    ("reset identifier number", "POST", "/auth/customer/emailpass/reset-password", {}, {"identifier": 5}),
    ("reset identifier null", "POST", "/auth/customer/emailpass/reset-password", {}, {"identifier": None}),
    ("reset metadata string", "POST", "/auth/customer/emailpass/reset-password", {},
     {"identifier": "a@b.c", "metadata": "x"}),
    ("reset metadata array", "POST", "/auth/customer/emailpass/reset-password", {},
     {"identifier": "a@b.c", "metadata": [1]}),
    ("reset unknown keys", "POST", "/auth/customer/emailpass/reset-password", {},
     {"identifier": "a@b.c", "x": 1, "y": 2}),
    ("reset no body", "POST", "/auth/customer/emailpass/reset-password", {}, None),
    ("reset other actor unknown email", "POST", "/auth/seller/emailpass/reset-password", {},
     {"identifier": "zzzzzzzzz-auth-nobody@example.com"}),
    ("update user other provider", "POST", "/auth/user/github/update", {}, {"password": "x"}),
    ("update bad token", "POST", "/auth/customer/emailpass/update", bearer("nope"), {"password": "x"}),
    ("update no token text body", "POST", "/auth/customer/emailpass/update", {}, ("text/plain", "x")),
    ("update other secret", "POST", "/auth/customer/emailpass/update",
     bearer(jwt({"entity_id": "ana@example.com", "provider": "emailpass", "actor_type": "customer",
                 "purpose": "reset", "iat": 1796400000, "exp": 4102444800, "jti": "x"}, secret="other")),
     {"password": "x"}),
])

# --- Batch 7: validation (rust/app/src/validation.rs) --------------------------------------------
# The 400s of the admin writes' zod schemas (validateAndTransformBody, then the query schema), which
# a router layer answers before any handler: missing and wrong-typed fields, enum values, bounds,
# unknown keys (in the body, nested strict objects and the query), issues under array elements
# (reported as "required"), unions, refinements, the three-issue cap. Then what it leaves to
# Medusa: a field it does not model (a preprocessed name that throws, a discriminated union, a
# boolean string), a valid body (the route's own answer), no token, a query it does not parse
# alike. No case writes: every id is missing or the body is refused first.
VA = ORDERS_ADMIN
pm = "/admin/products/prod_missing"
write("zzzzzzzzz-validation.jsonl", [
    # customers
    ("customer create bad email", "POST", "/admin/customers", VA, {"email": "nope"}),
    ("customer create types", "POST", "/admin/customers", VA,
     {"email": 1, "first_name": {}, "phone": [1, [2, 3]], "last_name": True, "x": 1}),
    ("customer create metadata list", "POST", "/admin/customers", VA, {"metadata": [1, None, "a"]}),
    ("customer create query", "POST", "/admin/customers?x=1&fields=id", VA, {"first_name": None}),
    ("customer update email number", "POST", "/admin/customers/cus_missing", VA, {"email": 5.5}),
    ("customer update unknown key", "POST", "/admin/customers/cus_missing", VA, {"has_account": True}),
    ("customer address unknown key", "POST", "/admin/customers/cus_missing/addresses", VA,
     {"street": "x", "is_default_billing": "yes"}),
    ("customer address update types", "POST", "/admin/customers/cus_missing/addresses/cuaddr_missing", VA,
     {"city": 1, "metadata": "m"}),
    ("customer groups link not a list", "POST", "/admin/customers/cus_missing/customer-groups", VA,
     {"add": "cusgroup_1", "remove": [1, "a"]}),
    # users
    ("user me unknown key", "POST", "/admin/users/me", VA, {"email": "x@example.com"}),
    ("user update types", "POST", "/admin/users/${USER}", VA, {"first_name": 1, "avatar_url": False}),
    ("user update query", "POST", "/admin/users/${USER}?limit=1", VA, {"first_name": None}),
    ("user update missing metadata list", "POST", "/admin/users/user_missing?fields=id", VA, {"metadata": []}),
    # products
    ("product create empty", "POST", "/admin/products", VA, {}),
    ("product create types", "POST", "/admin/products", VA, {"title": 1, "status": "live", "images": "a"}),
    ("product update options removed", "POST", pm, VA, {"options": [], "title": "x"}),
    ("product update unknown key", "POST", pm, VA, {"zz": 1}),
    ("product update variants under a list", "POST", pm, VA, {"variants": [{"title": 1, "prices": "p"}]}),
    ("products batch unknown key", "POST", "/admin/products/batch", VA, {"upsert": []}),
    ("products batch delete numbers", "POST", "/admin/products/batch", VA, {"delete": [1, 2]}),
    ("variant create empty", "POST", pm + "/variants", VA, {}),
    ("variant update types", "POST", pm + "/variants/variant_missing", VA,
     {"title": 1, "manage_inventory": "yes", "prices": [{"amount": "1"}]}),
    ("variants batch unknown key", "POST", pm + "/variants/batch", VA, {"remove": []}),
    ("options batch unknown key", "POST", pm + "/options/batch", VA, {"replace": []}),
    ("variant items batch nested key", "POST", pm + "/variants/inventory-items/batch", VA,
     {"create": [{"variant_id": "v", "inventory_item_id": "i", "required_quantity": 1, "x": 1}]}),
    ("variant item create string quantity", "POST", pm + "/variants/variant_missing/inventory-items", VA,
     {"inventory_item_id": "iitem_missing", "required_quantity": "2"}),
    ("variant item update query", "POST", pm + "/variants/variant_missing/inventory-items/iitem_missing?order=id",
     VA, {"required_quantity": 2}),
    ("image variants batch types", "POST", pm + "/images/img_missing/variants/batch", VA, {"add": "v"}),
    ("variant images batch unknown key", "POST", pm + "/variants/variant_missing/images/batch", VA, {"x": 1}),
    # product tags, categories, options
    ("tag create empty", "POST", "/admin/product-tags", VA, {}),
    ("tag create value number", "POST", "/admin/product-tags", VA, {"value": 3, "metadata": None}),
    ("tag update unknown key", "POST", "/admin/product-tags/ptag_missing", VA, {"label": "x"}),
    ("category create types", "POST", "/admin/product-categories", VA,
     {"handle": 1, "is_active": "true", "rank": "1"}),
    ("category update unknown key", "POST", "/admin/product-categories/pcat_missing", VA, {"products": []}),
    ("category link not a list", "POST", "/admin/product-categories/pcat_missing/products", VA, {"add": "prod_1"}),
    ("category link query", "POST", "/admin/product-categories/pcat_missing/products?limit=1", VA, {"add": []}),
    ("option create empty", "POST", "/admin/product-options", VA, {}),
    ("option update values not a list", "POST", "/admin/product-options/opt_missing", VA, {"values": "A"}),
    ("option value update unknown key", "POST", "/admin/product-options/opt_missing/values/optval_missing", VA,
     {"label": "x"}),
    # inventory
    ("item create unknown key", "POST", "/admin/inventory-items", VA, {"sku": "ZZ-VAL-1", "zz": 1}),
    ("item create types", "POST", "/admin/inventory-items", VA, {"sku": 1, "requires_shipping": "no", "weight": "1"}),
    ("item update location levels", "POST", "/admin/inventory-items/iitem_missing", VA, {"location_levels": []}),
    ("level create no location", "POST", "/admin/inventory-items/iitem_missing/location-levels", VA,
     {"stocked_quantity": 1}),
    ("level update negative", "POST", "/admin/inventory-items/iitem_missing/location-levels/sloc_missing", VA,
     {"stocked_quantity": -1, "incoming_quantity": -2}),
    ("levels batch nested negative", "POST", "/admin/inventory-items/location-levels/batch", VA,
     {"update": [{"inventory_item_id": "i", "location_id": "l", "incoming_quantity": -1}], "force": "yes"}),
    ("item levels batch nested types", "POST", "/admin/inventory-items/iitem_missing/location-levels/batch", VA,
     {"create": [{"stocked_quantity": 1}], "delete": "ilev_1"}),
    # stock locations
    ("location create unknown key", "POST", "/admin/stock-locations", VA, {"name": " ZZ ", "foo": 1}),
    ("location update address types", "POST", "/admin/stock-locations/sloc_missing", VA,
     {"address": {"address_1": 1}}),
    ("location update unknown key", "POST", "/admin/stock-locations/sloc_missing", VA, {"name": "x", "x": 1}),
    ("location set unknown key", "POST", "/admin/stock-locations/sloc_missing/fulfillment-sets", VA,
     {"name": "ZZ set", "type": "shipping", "x": 1}),
    ("location set empty", "POST", "/admin/stock-locations/sloc_missing/fulfillment-sets", VA, {}),
    ("location channels unknown key", "POST", "/admin/stock-locations/sloc_missing/sales-channels", VA,
     {"add": [], "x": 1}),
    ("location providers not a list", "POST", "/admin/stock-locations/sloc_missing/fulfillment-providers", VA,
     {"remove": "manual_manual"}),
    # regions, tax rates, return reasons
    ("region create name number", "POST", "/admin/regions", VA, {"name": 1, "currency_code": "usd"}),
    ("region create empty", "POST", "/admin/regions", VA, {}),
    ("region update countries", "POST", "/admin/regions/reg_missing", VA, {"countries": "de", "zz": 1}),
    ("tax rate create no name", "POST", "/admin/tax-rates", VA, {"tax_region_id": "txreg_missing", "code": "X"}),
    ("tax rate create types", "POST", "/admin/tax-rates", VA,
     {"tax_region_id": 1, "code": "X", "name": "X", "rate": "5", "rules": [{"reference": "product"}]}),
    ("tax rate update unknown key", "POST", "/admin/tax-rates/txr_missing", VA, {"tax_region_id": "t"}),
    ("tax rate rule empty", "POST", "/admin/tax-rates/txr_missing/rules", VA, {}),
    ("return reason create no label", "POST", "/admin/return-reasons", VA, {"value": "x"}),
    ("return reason update partial", "POST", "/admin/return-reasons/rr_missing", VA, {"label": "X"}),
    # shipping options
    ("shipping option create type and type id", "POST", "/admin/shipping-options", VA,
     {"name": "ZZ", "service_zone_id": "s", "shipping_profile_id": "p", "provider_id": "manual_manual",
      "price_type": "flat", "type_id": "t", "type": {"label": "l", "code": "c"}, "prices": []}),
    ("shipping option create none and unknown key", "POST", "/admin/shipping-options", VA,
     {"name": "ZZ", "service_zone_id": "s", "shipping_profile_id": "p", "provider_id": "manual_manual",
      "price_type": "flat", "prices": [], "x": 1}),
    ("shipping option create prices under a list", "POST", "/admin/shipping-options", VA,
     {"name": "ZZ", "service_zone_id": "s", "shipping_profile_id": "p", "provider_id": "manual_manual",
      "price_type": "bad", "type_id": "t", "prices": [{"amount": 1}]}),
    ("shipping option update null metadata", "POST", "/admin/shipping-options/so_missing", VA, {"metadata": None}),
    ("shipping option update both types", "POST", "/admin/shipping-options/so_missing", VA,
     {"type_id": "t", "type": {"label": "l", "code": "c"}}),
    ("shipping option rules bad operator", "POST", "/admin/shipping-options/so_missing/rules/batch", VA,
     {"create": [{"attribute": "a", "operator": "like", "value": "v"}]}),
    # promotions
    ("promotion create buyget", "POST", "/admin/promotions", VA,
     {"code": "ZZ-BUYGET", "type": "buyget", "application_method": {"type": "percentage", "target_type": "items",
                                                                    "allocation": "across", "value": 12}}),
    ("promotion create types", "POST", "/admin/promotions", VA,
     {"code": 1, "type": "x", "application_method": {"value": "1"}}),
    ("promotion create automatic limit", "POST", "/admin/promotions", VA,
     {"code": "ZZ-AUTO", "type": "standard", "is_automatic": True, "limit": 2,
      "application_method": {"type": "fixed", "target_type": "order", "value": 1, "currency_code": "eur"}}),
    ("promotion update unknown key", "POST", "/admin/promotions/promo_missing", VA, {"campaign": {}}),
    ("promotion update limit fraction", "POST", "/admin/promotions/promo_missing", VA, {"limit": 1.5}),
    ("promotion rules bad operator", "POST", "/admin/promotions/promo_missing/rules/batch", VA,
     {"create": [{"attribute": "region.id", "operator": "like", "values": ["r"]}]}),
    ("promotion target rules fields query", "POST", "/admin/promotions/promo_missing/target-rules/batch?fields=id",
     VA, {"create": []}),
    ("promotion buy rules unknown key", "POST", "/admin/promotions/promo_missing/buy-rules/batch", VA,
     {"update": [{"id": "r", "values": "v", "x": 1}]}),
    # service zones
    ("zone create unknown key", "POST", "/admin/fulfillment-sets/fuset_missing/service-zones", VA,
     {"name": "ZZ zone", "x": 1}),
    ("zone create empty", "POST", "/admin/fulfillment-sets/fuset_missing/service-zones", VA, {}),
    ("zone update unknown key", "POST", "/admin/fulfillment-sets/fuset_missing/service-zones/serzo_missing", VA,
     {"zz": 1}),
    # payment capture
    ("capture zero", "POST", "/admin/payments/pay_missing/capture", VA, {"amount": 0}),
    ("capture string", "POST", "/admin/payments/pay_missing/capture", VA, {"amount": "5"}),
    ("capture unknown key", "POST", "/admin/payments/pay_missing/capture", VA, {"amount": 5, "note": "x"}),
    ("capture query", "POST", "/admin/payments/pay_missing/capture?limit=1", VA, {}),
    # left to Medusa
    ("left location name number", "POST", "/admin/stock-locations", VA, {"name": 1}),
    ("left zone geo zone union", "POST", "/admin/fulfillment-sets/fuset_missing/service-zones", VA,
     {"name": "ZZ zone", "geo_zones": [{"type": "city", "country_code": "pe"}]}),
    ("left valid body missing payment", "POST", "/admin/payments/pay_missing/capture", VA, {"amount": 5}),
    ("left no token", "POST", "/admin/payments/pay_missing/capture", {}, {"amount": 0}),
    ("left dotted query", "POST", "/admin/payments/pay_missing/capture?a.b=1", VA, {"amount": "5"}),
    ("left boolean string", "POST", pm, VA, {"discountable": "maybe"}),
])

# --- Batch 7: configuration read by Rust (rust/app/src/config.rs, admin/configuration.rs) -------
# Feature flags, plugins and the search indexes from the configuration rustdusa reads itself
# (rust/app/medusa-config.json, written by reference/src/scripts/dump-config.ts), and the
# translation settings, statistics and entities. Named zzzzzzzzz- to record after every other
# file. Nothing here writes (translations with values are in scenarios/config-views.json).
# `GET /admin/modules` is left out: Medusa lists the module keys in the order they finished
# loading, which changes between runs.
CF_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
CF_TAG = sql("select id from product_tag where deleted_at is null and value = 'cotton'")
tr = "/admin/translations"
write("zzzzzzzzz-config.jsonl", [
    ("feature flags no token", "GET", "/admin/feature-flags", {}, None),
    ("feature flags query", "GET", "/admin/feature-flags?x=1&fields=id", CF_ADMIN, None),
    ("feature flags bad token", "GET", "/admin/feature-flags", {"authorization": "Bearer nope"}, None),
    ("plugins query", "GET", "/admin/plugins?limit=1", CF_ADMIN, None),
    ("plugins no token", "GET", "/admin/plugins", {}, None),
    ("search indexes query", "GET", "/admin/search-indexes?x=1", CF_ADMIN, None),
    ("search index delete other", "DELETE", "/admin/search-indexes/customer-index", CF_ADMIN, None),
    ("search index delete no token", "DELETE", "/admin/search-indexes/product", {}, None),
    ("translation settings of a type", "GET", f"{tr}/settings?entity_type=product", CF_ADMIN, None),
    ("translation settings active", "GET", f"{tr}/settings?is_active=true", CF_ADMIN, None),
    ("translation settings inactive", "GET", f"{tr}/settings?is_active=FALSE", CF_ADMIN, None),
    ("translation settings unknown type", "GET", f"{tr}/settings?entity_type=nope", CF_ADMIN, None),
    ("translation settings bad flag", "GET", f"{tr}/settings?is_active=maybe", CF_ADMIN, None),
    ("translation statistics products", "GET", f"{tr}/statistics?locales=fr-fr&entity_types=product",
     CF_ADMIN, None),
    ("translation statistics variants", "GET",
     f"{tr}/statistics?locales=de-DE&entity_types=product_variant", CF_ADMIN, None),
    ("translation statistics unknown type", "GET", f"{tr}/statistics?locales=fr-FR&entity_types=nope",
     CF_ADMIN, None),
    ("translation statistics two locales", "GET",
     f"{tr}/statistics?locales=fr-FR&locales=de-DE&entity_types=product_tag", CF_ADMIN, None),
    ("translation entities variants page", "GET", f"{tr}/entities?type=product_variant&limit=2&offset=1",
     CF_ADMIN, None),
    ("translation entities regions", "GET", f"{tr}/entities?type=region", CF_ADMIN, None),
    ("translation entities by id", "GET", f"{tr}/entities?type=product_tag&id={CF_TAG}", CF_ADMIN, None),
])

# Files and background work (rust/app/src/admin/files_exports.rs, background.rs). Only what is
# the same on every run: a file that is not on disk, the import confirmations of transactions
# that do not exist, the refusals of the export. Uploads (named by Date.now()), started exports
# (a new transaction id, a file and a notification written in the background) and the webhook of
# an enabled provider (an event delayed five seconds, with the request's host) are checked by
# scenarios/files-background.json.
write("zzzzzzzzz-files.jsonl", [
    ("upload missing file", "GET", "/admin/uploads/missing-file.txt", MFA, None),
    ("upload delete missing file", "DELETE", "/admin/uploads/missing-file.txt", MFA, None),
    ("upload missing private file", "GET", "/admin/uploads/private-1-missing.csv", MFA, None),
    ("upload fields query", "POST", "/admin/uploads?fields=id,url", MFA, {}),
    ("upload unknown query", "POST", "/admin/uploads?x=1", MFA, {}),
    ("product imports confirm empty body", "POST", "/admin/products/imports/tx_none/confirm", MFA, {}),
    ("product import confirm empty body", "POST", "/admin/products/import/tx_none/confirm", MFA, {}),
    ("customer export bad format with filter", "POST", "/admin/customers/export?email=ana@example.com",
     MFA, {"format": "xml"}),
    ("customer export bad batch size", "POST", "/admin/customers/export", MFA, {"batch_size": True}),
])

# ---------------------------------------------------------------------------------------------
# Store depth (rust/app/src/store/store_depth.rs): the refusals of the Store API reads and of
# POST /store/returns and /store/customers(/me) in Medusa's middleware order (publishable key,
# authenticate, body and query zod, the routes' pricing context and 404s), and reads a customer's
# token does not change. Named zzzzzzzzzz- to record after every other file. Nothing here writes:
# every write is refused before its workflow (a valid body with an invalid query is refused by
# the query validator first).
V["SD_PRODUCT"] = sql("select id from product where handle = 'shorts'")
SD_RETURN = {"order_id": "${ORDER}", "items": [{"id": "nope", "quantity": 1}],
             "return_shipping": {"option_id": "so_zz_missing"}}
so, pp, rr = "/store/shipping-options", "/store/payment-providers", "/store/return-reasons"
pv, pr = "/store/product-variants", "/store/products"
write("zzzzzzzzzz-store.jsonl", [
    # GET /store/orders/:id
    ("order no key", "GET", "/store/orders/${ORDER}?fields=id", {}, None),
    ("order unknown key", "GET", "/store/orders/${ORDER}?fields=id&offset=1", KEY, None),
    ("order two unknown keys", "GET", "/store/orders/${ORDER}?limit=1&q=x", KEY, None),
    ("order missing", "GET", "/store/orders/order_zz_missing", KEY, None),
    ("order missing logged in", "GET", "/store/orders/order_zz_missing?fields=id", AUTH, None),
    ("order logged in", "GET", "/store/orders/${ORDER}?fields=id,email", AUTH, None),
    # GET /store/orders
    ("orders unknown key", "GET", "/store/orders?fields=id&zz=1", AUTH, None),
    ("orders bad status", "GET", "/store/orders?status=nope&fields=id", AUTH, None),
    ("orders status", "GET", "/store/orders?status=pending&fields=id", AUTH, None),
    ("orders bad limit", "GET", "/store/orders?limit=abc", AUTH, None),
    # GET /store/shipping-options
    ("shipping options no cart and unknown", "GET", so + "?zz=1", KEY, None),
    ("shipping options bad is_return", "GET", so + "?cart_id=${CART_EMPTY}&is_return=Nope", KEY, None),
    ("shipping options bad limit", "GET", so + "?cart_id=${CART_EMPTY}&limit=abc", KEY, None),
    ("shipping options no key", "GET", so + "?cart_id=${CART_EMPTY}&fields=id", {}, None),
    # GET /store/payment-providers
    ("payment providers no region", "GET", pp + "?limit=5", KEY, None),
    ("payment providers empty region", "GET", pp + "?region_id=&limit=5", KEY, None),
    ("payment providers order desc", "GET", pp + "?region_id=${REGION}&order=-id", KEY, None),
    ("payment providers order other", "GET", pp + "?region_id=${REGION}&order=is_enabled", KEY, None),
    # GET /store/return-reasons
    ("return reasons unknown", "GET", rr + "?q=x", KEY, None),
    ("return reasons limit 0 order", "GET", rr + "?limit=0&order=created_at", KEY, None),
    ("return reasons order value", "GET", rr + "?order=value&fields=id,value", KEY, None),
    ("return reasons no key", "GET", rr, {}, None),
    # GET /store/product-variants(/:id)
    ("variants bad backorder", "GET", pv + "?fields=id&allow_backorder=no", KEY, None),
    ("variants price without region", "GET", pv + "?fields=id,calculated_price", KEY, None),
    ("variants unknown region", "GET", pv + "?fields=id&region_id=reg_zz_missing", KEY, None),
    ("variants logged in", "GET", pv + "?fields=id,sku&limit=2", AUTH, None),
    ("variants logged in with price", "GET", pv + "?fields=id&limit=2&region_id=${REGION}", AUTH, None),
    ("variant missing", "GET", pv + "/variant_zz_missing", KEY, None),
    ("variant of draft product", "GET", pv + "/${VARIANT_DRAFT}?fields=id", KEY, None),
    ("variant logged in", "GET", pv + "/${VARIANT}?fields=id,sku", AUTH, None),
    ("variant price without region", "GET", pv + "/variant_zz_missing?fields=id,calculated_price", KEY, None),
    # GET /store/products/:id
    ("product missing", "GET", pr + "/prod_zz_missing", KEY, None),
    ("product price without region", "GET", pr + "/${SD_PRODUCT}?fields=id,*variants.calculated_price", KEY, None),
    ("product unknown region", "GET", pr + "/${SD_PRODUCT}?fields=id&region_id=reg_zz_missing", KEY, None),
    ("product bad offset", "GET", pr + "/${SD_PRODUCT}?offset=xyz", KEY, None),
    ("product logged in", "GET", pr + "/${SD_PRODUCT}?fields=id,handle", AUTH, None),
    ("product unknown filter", "GET", pr + "/${SD_PRODUCT}?zz=1", KEY, None),
    # GET /store/product-tags/:id, /store/product-types/:id
    ("tag missing", "GET", "/store/product-tags/ptag_zz_missing", KEY, None),
    ("type missing fields", "GET", "/store/product-types/ptyp_zz_missing?fields=id,value", KEY, None),
    # POST /store/returns
    ("return no key", "POST", "/store/returns", {}, SD_RETURN),
    ("return empty body", "POST", "/store/returns", KEY, {}),
    ("return bad shipping", "POST", "/store/returns", KEY, {**SD_RETURN, "return_shipping": {"price": "x"}}),
    ("return unknown query", "POST", "/store/returns?zz=1", KEY, SD_RETURN),
    ("return items with fields", "POST", "/store/returns?fields=id,status", KEY, SD_RETURN),
    # POST /store/customers, /store/customers/me
    ("create customer logged in other email", "POST", "/store/customers", AUTH, {"email": "sd@example.com"}),
    ("create customer logged in bad body", "POST", "/store/customers", AUTH, {"email": 1, "zz": True}),
    ("create customer missing identity", "POST", "/store/customers", actorless("authid_zz_missing"),
     {"email": "sd-2@example.com", "first_name": "Sd"}),
    ("update me unknown key", "POST", "/store/customers/me", AUTH, {"emaill": "x@example.com"}),
    ("update me bad type", "POST", "/store/customers/me", AUTH, {"first_name": 1}),
    ("update me unknown query", "POST", "/store/customers/me?offset=1", AUTH, {"first_name": "Ana"}),
    ("update me no key", "POST", "/store/customers/me", {"authorization": AUTH["authorization"]},
     {"first_name": "Ana"}),
])

# --- Batch 8: MFA and the rest of auth, users, invites, API keys (auth_mfa_key.rs, users_writes.rs,
# api_key_writes.rs) -------------------------------------------------------------------------------
# Recorded without an MFA key (the reference sets none): the factor routes past their refusals
# with a key, the login challenge and its verification are in scenarios/auth-mfa-flow.json. Here: a
# token whose MFA challenge was completed (it passes `authenticate` like a plain one), the
# refusals that need no key, and the users/invites/API keys errors that write nothing (or only
# the workflow's event). Named zzzzzzzzzz- to record after every other file; nothing here changes
# what an earlier file's case reads.
M8 = MFA
M8_DONE = MFA_DONE
M8_PENDING = MFA_PENDING
write("zzzzzzzzzz-mfa.jsonl", [
    ("factors with a completed challenge", "GET", "/auth/mfa/factors", M8_DONE, None),
    ("recovery codes with a completed challenge", "POST", "/auth/mfa/recovery-codes", M8_DONE, {"count": 3}),
    ("disable a factor that is not there", "DELETE", "/auth/mfa/factors/authmfa_none", M8_DONE,
     {"method": "totp", "code": "123456"}),
    ("verify a factor that is not there", "POST", "/auth/mfa/factors/authmfa_none/verify", M8, {"code": "123456"}),
    ("challenge nobody made", "POST", "/auth/mfa/challenges/authmfachal_none/verify", M8_PENDING,
     {"method": "totp", "code": "123456"}),
    ("enrol without a key, completed challenge", "POST", "/auth/mfa/factors", M8_DONE, {"provider": "totp"}),
    ("me with a completed challenge", "GET", "/admin/users/me?fields=id,email", M8_DONE, None),
    ("me with a pending challenge", "GET", "/admin/users/me", M8_PENDING, None),
    ("api keys with a completed challenge", "GET", "/admin/api-keys?fields=id,type&order=id", M8_DONE, None),
    ("update a user that is not there", "POST", "/admin/users/user_none_b8", M8, {"last_name": "Y"}),
    ("delete a user that is not there", "DELETE", "/admin/users/user_none_b8", M8, None),
    ("delete an invite that is not there", "DELETE", "/admin/invites/invite_none_b8", M8, None),
    ("resend an invite that is not there", "POST", "/admin/invites/invite_none_b8/resend", M8, None),
    ("invite with an unknown key", "POST", "/admin/invites", M8, {"email": "b8-invite@example.com", "y": 2}),
    ("invite with a number for the email", "POST", "/admin/invites", M8, {"email": 5}),
    ("invite without an email", "POST", "/admin/invites", M8, {"metadata": None}),
    ("invite the admin's email", "POST", "/admin/invites", M8, {"email": "admin@example.com", "metadata": {"a": 1}}),
    ("invite the admin's email with fields", "POST", "/admin/invites?fields=id", M8, {"email": "admin@example.com"}),
    ("accept without credentials", "POST", "/admin/invites/accept?token=abc", {}, {"first_name": "Z"}),
    ("accept without credentials or body", "POST", "/admin/invites/accept", {}, None),
    ("revoke a missing key in a fraction", "POST", "/admin/api-keys/apk_none_b8/revoke", M8, {"revoke_in": 2.5}),
    ("revoke a missing key negative", "POST", "/admin/api-keys/apk_none_b8/revoke", M8, {"revoke_in": -3}),
])

# --- Batch 8: the rest of the configuration routes (admin/configuration.rs, translation_writes.rs)
# `GET /admin/search` over entities named in `entity`, reindexing an index the search module does
# not define, the translation and translation settings batches, and the translation reads past
# their simple cases. Named zzzzzzzzzz- (ten z) to record after every earlier file; the
# translations written here are the only ones in the recorded database. Updates and deletes of
# rows made here need their new ids: they are in scenarios/config-batch.json. `GET /admin/modules`
# is still left out (Medusa's order changes between runs, rust/research/config.md).
CF_TAG_SUMMER = sql("select id from product_tag where deleted_at is null and value = 'summer'")
CF_TAG_UNUSED = sql("select id from product_tag where deleted_at is null and value = 'unused'")
CF_TAG_SETTING = sql("select id from translation_settings where entity_type = 'product_tag'")
sr = "/admin/search"
si = "/admin/search-indexes"
write("zzzzzzzzzz-config.jsonl", [
    ("search a customer", "GET", f"{sr}?entity=customer&q=Paz", CF_ADMIN, None),
    ("search two entities", "GET", f"{sr}?entity=region,product_tag&q=e&limit=2", CF_ADMIN, None),
    ("search a page", "GET", f"{sr}?entity=product_tag&limit=1&offset=1", CF_ADMIN, None),
    ("search without q", "GET", f"{sr}?entity=user,sales_channel,stock_location,shipping_profile",
     CF_ADMIN, None),
    ("search api keys", "GET", f"{sr}?entity=publishable_api_key,secret_api_key", CF_ADMIN, None),
    ("search settings entities", "GET",
     f"{sr}?entity=product_type,product_collection,customer_group,campaign,tax_region,return_reason&q=a",
     CF_ADMIN, None),
    ("search two tokens", "GET", f"{sr}?entity=customer&q=ana%20example", CF_ADMIN, None),
    ("search a repeated entity", "GET", f"{sr}?entity=region,region&q=eur", CF_ADMIN, None),
    ("search an empty q", "GET", f"{sr}?entity=region&q=", CF_ADMIN, None),
    ("search unknown entity", "GET", f"{sr}?entity=region,nope", CF_ADMIN, None),
    ("search zero limit", "GET", f"{sr}?entity=region&limit=0", CF_ADMIN, None),
    ("search limit too big", "GET", f"{sr}?entity=region&limit=101", CF_ADMIN, None),
    ("search unknown key", "GET", f"{sr}?entity=region&fields=id", CF_ADMIN, None),
    ("search every entity", "GET", f"{sr}?q=zzz", CF_ADMIN, None),
    ("search price lists", "GET", f"{sr}?entity=price_list", CF_ADMIN, None),
    ("search orders", "GET", f"{sr}?entity=order&q=1", CF_ADMIN, None),
    ("search no token", "GET", f"{sr}?entity=region", {}, None),
    ("reindex an index not defined", "POST", f"{si}/product/reindex", CF_ADMIN, {}),
    ("reindex with a strategy", "POST", f"{si}/product/reindex", CF_ADMIN, {"strategy": "swap"}),
    ("reindex with filters", "POST", f"{si}/customer-index/reindex", CF_ADMIN, {"filters": {"a": 1}}),
    ("reindex since", "POST", f"{si}/product/reindex", CF_ADMIN, {"since": "2026-01-01T00:00:00Z"}),
    ("reindex bad strategy", "POST", f"{si}/product/reindex", CF_ADMIN, {"strategy": "all"}),
    ("reindex unknown key", "POST", f"{si}/product/reindex", CF_ADMIN, {"x": 1}),
    ("reindex no token", "POST", f"{si}/product/reindex", {}, {}),
    ("search index delete query", "DELETE", f"{si}/product?x=1", CF_ADMIN, None),
    ("translation settings unknown key", "GET", f"{tr}/settings?x=1", CF_ADMIN, None),
    ("translation entities two ids", "GET",
     f"{tr}/entities?type=product_tag&id={CF_TAG}&id={CF_TAG_SUMMER}", CF_ADMIN, None),
    ("translations batch empty", "POST", f"{tr}/batch", CF_ADMIN, {}),
    ("translations batch create one", "POST", f"{tr}/batch", CF_ADMIN,
     {"create": [{"reference_id": CF_TAG, "reference": "product_tag", "locale_code": "fr-FR",
                  "translations": {"value": "coton"}}], "update": [], "delete": []}),
    ("translations batch create with an extra key", "POST", f"{tr}/batch?fields=id", CF_ADMIN,
     {"create": [{"reference_id": CF_TAG_SUMMER, "reference": "product_tag", "locale_code": "de-de",
                  "translations": {"value": "Sommer", "note": "not translatable"}}]}),
    ("translations batch create of another type", "POST", f"{tr}/batch", CF_ADMIN,
     {"create": [{"reference_id": "nope_1", "reference": "nope", "locale_code": "fr-FR",
                  "translations": {"value": "x"}}]}),
    ("translations batch create an empty value", "POST", f"{tr}/batch", CF_ADMIN,
     {"create": [{"reference_id": CF_TAG_UNUSED, "reference": "product_tag", "locale_code": "fr-FR",
                  "translations": {"value": ""}}]}),
    ("translations batch create a duplicate", "POST", f"{tr}/batch", CF_ADMIN,
     {"create": [{"reference_id": CF_TAG, "reference": "product_tag", "locale_code": "fr-FR",
                  "translations": {"value": "encore"}}]}),
    # Two creates in one batch are not recordable: Medusa makes both ids in one millisecond and
    # answers them by id, so their order is random. One create per request instead.
    ("translations batch create one more", "POST", f"{tr}/batch", CF_ADMIN,
     {"create": [{"reference_id": CF_TAG, "reference": "product_tag", "locale_code": "it-IT",
                  "translations": {"value": "cotone"}}]}),
    ("translations batch create another", "POST", f"{tr}/batch", CF_ADMIN,
     {"create": [{"reference_id": CF_TAG_SUMMER, "reference": "product_tag", "locale_code": "it-IT",
                  "translations": {"value": "estate"}}]}),
    ("translations batch delete a missing one", "POST", f"{tr}/batch", CF_ADMIN,
     {"delete": ["trans_missing"]}),
    ("translations batch update a missing one", "POST", f"{tr}/batch", CF_ADMIN,
     {"update": [{"id": "trans_missing", "translations": {"value": "x"}}]}),
    ("translations batch no reference", "POST", f"{tr}/batch", CF_ADMIN,
     {"create": [{"reference_id": CF_TAG, "locale_code": "fr-FR", "translations": {}}]}),
    ("translations batch number value", "POST", f"{tr}/batch", CF_ADMIN,
     {"create": [{"reference_id": CF_TAG, "reference": "product_tag", "locale_code": "fr-FR",
                  "translations": {"value": 1}}]}),
    ("translations batch unknown key", "POST", f"{tr}/batch", CF_ADMIN, {"upsert": []}),
    ("translations batch no token", "POST", f"{tr}/batch", {}, {}),
    ("translations after batch", "GET", f"{tr}?fields=id,reference_id,locale_code,translations",
     CF_ADMIN, None),
    ("translations of a locale after batch", "GET", f"{tr}?locale_code=fr-FR", CF_ADMIN, None),
    ("translation entities after batch", "GET", f"{tr}/entities?type=product_tag", CF_ADMIN, None),
    ("translation statistics after batch", "GET",
     f"{tr}/statistics?locales=fr-FR&locales=de-DE&locales=fr-fr&entity_types=product_tag&entity_types=nope",
     CF_ADMIN, None),
    ("translation settings batch empty", "POST", f"{tr}/settings/batch", CF_ADMIN, {}),
    ("translation settings batch deactivate", "POST", f"{tr}/settings/batch", CF_ADMIN,
     {"update": [{"id": CF_TAG_SETTING, "is_active": False}]}),
    ("translation statistics after deactivate", "GET",
     f"{tr}/statistics?locales=fr-FR&entity_types=product_tag", CF_ADMIN, None),
    ("translation settings batch reactivate", "POST", f"{tr}/settings/batch", CF_ADMIN,
     {"update": [{"id": CF_TAG_SETTING, "is_active": True, "fields": ["value"]}]}),
    ("translation settings batch invalid entity", "POST", f"{tr}/settings/batch", CF_ADMIN,
     {"create": [{"entity_type": "nope", "fields": ["x"]}]}),
    ("translation settings batch invalid field", "POST", f"{tr}/settings/batch", CF_ADMIN,
     {"update": [{"id": CF_TAG_SETTING, "fields": ["value", "nope"]}]}),
    ("translation settings batch duplicate", "POST", f"{tr}/settings/batch", CF_ADMIN,
     {"create": [{"entity_type": "product_tag", "fields": ["value"]}]}),
    ("translation settings batch delete a missing one", "POST", f"{tr}/settings/batch", CF_ADMIN,
     {"delete": ["trset_missing"]}),
    ("translation settings batch no fields", "POST", f"{tr}/settings/batch", CF_ADMIN,
     {"create": [{"entity_type": "region"}]}),
    ("translation settings after batch", "GET", f"{tr}/settings?entity_type=product_tag", CF_ADMIN, None),
    ("translation statistics after settings", "GET",
     f"{tr}/statistics?locales=fr-FR&entity_types=product_tag", CF_ADMIN, None),
])

# --- Batch 8: workflow engine routes (rust/app/src/admin/workflow_executions.rs,
# workflow_execution_writes.rs) ---------------------------------------------------------------------
# The fixture's one execution (complete-cart), read with its timestamps (Node reads the
# `timestamp without time zone` columns in its local time zone) and through the list filters; the
# lists are pinned to its transaction id, as files recorded before this one may leave other
# executions. `run` of a workflow id Medusa does not register (404) and the validators' 400s of
# `run` and `steps/*`; running a registered workflow and the event streams (`subscribe`, which
# never end) are not recorded: the streams are checked by tools/workflows-check.sh. Named
# zzzzzzzzzz- to record after every other file. Nothing here writes.
WF_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
WF_ID = sql("select id from workflow_execution where workflow_id = 'complete-cart' order by created_at limit 1")
WF_TX = sql("select transaction_id from workflow_execution where id = '%s'" % WF_ID)
we = "/admin/workflows-executions"
write("zzzzzzzzzz-workflows.jsonl", [
    ("execution timestamps", "GET", f"{we}/{WF_ID}?fields=id,created_at,updated_at,deleted_at", WF_ADMIN, None),
    ("execution by workflow timestamps", "GET", f"{we}/complete-cart/{WF_TX}?fields=state,updated_at",
     WF_ADMIN, None),
    ("list by transaction", "GET", f"{we}?transaction_id={WF_TX}", WF_ADMIN, None),
    ("list by workflow and transaction", "GET",
     f"{we}?workflow_id=complete-cart&transaction_id={WF_TX}&fields=id,state,created_at", WF_ADMIN, None),
    ("list by state", "GET", f"{we}?state=done&transaction_id={WF_TX}&fields=id,workflow_id", WF_ADMIN, None),
    ("list by workflow ids", "GET",
     f"{we}?workflow_id[]=nope&workflow_id[]=complete-cart&transaction_id={WF_TX}&fields=id", WF_ADMIN, None),
    ("list by repeated state", "GET", f"{we}?state=failed&state=done&transaction_id={WF_TX}&fields=id",
     WF_ADMIN, None),
    ("list no match", "GET", f"{we}?state=nope&fields=id,state", WF_ADMIN, None),
    ("list page past the match", "GET", f"{we}?transaction_id={WF_TX}&offset=1&limit=5&fields=id", WF_ADMIN, None),
    ("list q", "GET", f"{we}?q=complete&transaction_id={WF_TX}&fields=id", WF_ADMIN, None),
    ("list order", "GET", f"{we}?order=-workflow_id&transaction_id={WF_TX}&fields=id", WF_ADMIN, None),
    ("list created at", "GET", f"{we}?created_at[$gt]=2000-01-01&transaction_id={WF_TX}&fields=id",
     WF_ADMIN, None),
    ("list zero limit", "GET", f"{we}?limit=0&transaction_id={WF_TX}&fields=id", WF_ADMIN, None),
    ("list unknown key", "GET", f"{we}?nope=1&fields=id", WF_ADMIN, None),
    ("run unknown with transaction", "POST", f"{we}/no-such-workflow/run", WF_ADMIN,
     {"transaction_id": "tx-zzzzzzzzzz", "input": {"a": [1, "b"]}}),
    ("run unknown with query", "POST", f"{we}/no-such-workflow/run?fields=id", WF_ADMIN, {"input": None}),
    ("run unknown bad transaction", "POST", f"{we}/no-such-workflow/run", WF_ADMIN, {"transaction_id": 5}),
    ("run unknown key", "POST", f"{we}/no-such-workflow/run", WF_ADMIN, {"nope": 1}),
    ("run registered bad transaction", "POST", f"{we}/delete-products/run", WF_ADMIN, {"transaction_id": []}),
    ("run unknown no token", "POST", f"{we}/no-such-workflow/run", {}, {}),
    ("step success missing step", "POST", f"{we}/delete-products/steps/success", WF_ADMIN,
     {"transaction_id": "t1", "response": {"a": 1}}),
    ("step failure wrong type", "POST", f"{we}/delete-products/steps/failure", WF_ADMIN,
     {"transaction_id": "t1", "step_id": 2}),
    ("step success query", "POST", f"{we}/no-such-workflow/steps/success?x=1", WF_ADMIN,
     {"transaction_id": "t1", "step_id": "s1", "action": "invoke"}),
])

# --- Batch 8: the admin catalog in depth (rust/app/src/admin_catalog) ---------------------------
# What the catalog routes forwarded before: Medusa's own refusals (a value, title, handle or SKU a
# live row has, an id that is not live, a rank naming no value, a product without options, an
# invalid handle, a variant missing an option or naming an unknown value, an option or value in
# use), the creates with metadata, a collection title in Latin letters, `fields=*products` on a
# new tag, list filters on collections, types and categories, and the category read that writes
# (`fields` replacing the defaults with the parent and the children in full: the page's
# `updated_at`). Named zzzzzzzzzz- to record after every other file; its rows are its own
# (`zcat-...`), the categories' tree moves are chained in scenarios/admin-catalog-depth.json.
CA = ORDERS_ADMIN
ZP = {"options": [{"title": "Size", "values": ["One", "Two"]}],
      "variants": [{"title": "One", "sku": "ZCAT-ONE", "options": {"Size": "One"},
                    "prices": [{"currency_code": "eur", "amount": 10}]}]}
write("zzzzzzzzzz-catalog.jsonl", [
    # tags, types, collections
    ("tag with metadata", "POST", "/admin/product-tags", CA,
     {"value": "zcat-tag", "metadata": {"k": "v", "n": 2, "nested": {"a": [1, "b"]}}}),
    ("tag value taken", "POST", "/admin/product-tags", CA, {"value": "zcat-tag"}),
    ("tag with products", "POST", "/admin/product-tags?fields=id,value,*products", CA, {"value": "zcat-tag-2"}),
    ("tag update missing", "POST", "/admin/product-tags/ptag_zcat_missing", CA, {"value": "x"}),
    ("tag delete missing", "DELETE", "/admin/product-tags/ptag_zcat_missing", CA, None),
    ("tags by value", "GET", "/admin/product-tags?value=zcat-tag&fields=id,value,metadata", CA, None),
    ("type with metadata", "POST", "/admin/product-types?fields=id,value,metadata", CA,
     {"value": "zcat-type", "metadata": {"z": 1, "a": "b"}}),
    ("type value taken", "POST", "/admin/product-types", CA, {"value": "zcat-type"}),
    ("type update missing", "POST", "/admin/product-types/ptyp_zcat_missing", CA, {"value": "x"}),
    ("type delete missing", "DELETE", "/admin/product-types/ptyp_zcat_missing", CA, None),
    ("types by value", "GET", "/admin/product-types?value=zcat-type&fields=id,value,metadata", CA, None),
    ("collection Latin title", "POST", "/admin/collections?fields=id,title,handle", CA,
     {"title": "Zcat Été Ñandú", "metadata": {"x": True}, "additional_data": {"y": 1}}),
    ("collection handle taken", "POST", "/admin/collections", CA,
     {"title": "Other", "handle": "zcat-été-ñandú"}),
    ("collection update missing", "POST", "/admin/collections/pcol_zcat_missing", CA, {"title": "x"}),
    ("collection delete missing", "DELETE", "/admin/collections/pcol_zcat_missing", CA, None),
    ("collection products missing", "POST", "/admin/collections/pcol_zcat_missing/products", CA,
     {"add": ["prod_zcat_missing"]}),
    ("collections by handle", "GET", "/admin/collections?handle=zcat-%C3%A9t%C3%A9-%C3%B1and%C3%BA&fields=id,title,metadata",
     CA, None),
    # categories
    ("category root with additional data", "POST", "/admin/product-categories?fields=id,name,handle", CA,
     {"name": "Zcat Root", "additional_data": {"a": 1}}),
    ("category handle taken", "POST", "/admin/product-categories", CA,
     {"name": "Again", "handle": "zcat-root"}),
    ("category parent missing", "POST", "/admin/product-categories", CA,
     {"name": "Orphan", "parent_category_id": "pcat_zcat_missing"}),
    ("category update missing", "POST", "/admin/product-categories/pcat_zcat_missing", CA, {"name": "x"}),
    ("category delete missing", "DELETE", "/admin/product-categories/pcat_zcat_missing", CA, None),
    ("category products missing", "POST", "/admin/product-categories/pcat_zcat_missing/products", CA,
     {"add": ["prod_zcat_missing"]}),
    ("categories by handle", "GET", "/admin/product-categories?handle=zcat-root&fields=id,name", CA, None),
    ("categories internal", "GET", "/admin/product-categories?is_internal=true&fields=id,name", CA, None),
    ("categories inactive", "GET",
     "/admin/product-categories?is_active=false&is_internal=false&fields=id,handle&limit=3", CA, None),
    ("categories bad flag", "GET", "/admin/product-categories?is_active=yes", CA, None),
    ("admin categories read that writes", "GET",
     "/admin/product-categories?handle=zcat-root&fields=name,*parent_category,*category_children", CA, None),
    ("store categories read that writes", "GET",
     "/store/product-categories?handle=shirts&fields=name,*parent_category,*category_children", KEY, None),
    # options
    ("option with metadata", "POST", "/admin/product-options", CA,
     {"title": "Zcat Meta", "values": ["A", "B"], "metadata": {"a": 1}}),
    ("option title taken", "POST", "/admin/product-options", CA, {"title": "Zcat Meta", "values": ["C"]}),
    ("option rank of unknown value", "POST", "/admin/product-options", CA,
     {"title": "Zcat Ranked", "values": ["A"], "ranks": {"A": 0, "B": 1}}),
    ("option update missing", "POST", "/admin/product-options/opt_zcat_missing", CA, {"title": "x"}),
    ("option delete missing", "DELETE", "/admin/product-options/opt_zcat_missing", CA, None),
    ("option value update missing", "POST", "/admin/product-options/opt_zcat_missing/values/optval_zcat", CA,
     {"value": "x"}),
    ("option value delete missing", "DELETE", "/admin/product-options/opt_zcat_missing/values/optval_zcat",
     CA, None),
    # products and variants
    ("product", "POST", "/admin/products?fields=id,handle,title", CA, {"title": "Zcat Mug", **ZP}),
    ("product no options", "POST", "/admin/products?fields=id", CA, {"title": "Zcat None", "options": []}),
    ("product bad handle", "POST", "/admin/products?fields=id", CA,
     {"title": "Zcat Bad", "handle": "zcat--bad", **ZP}),
    ("product variant missing an option", "POST", "/admin/products?fields=id", CA,
     {"title": "Zcat Missing", "options": ZP["options"],
      "variants": [{"title": "Lone", "options": {"Size": ""}, "prices": [{"currency_code": "eur", "amount": 1}]},
                   {"title": "Other", "prices": [{"currency_code": "eur", "amount": 1}]}]}),
    ("product unknown value", "POST", "/admin/products?fields=id", CA,
     {"title": "Zcat Unknown", "options": ZP["options"],
      "variants": [{"title": "X", "options": {"Size": "Three"}, "prices": [{"currency_code": "eur", "amount": 1}]}]}),
    ("product handle taken", "POST", "/admin/products?fields=id", CA, {"title": "Zcat Mug", **ZP}),
    ("product sku taken", "POST", "/admin/products?fields=id", CA, {"title": "Zcat Cup", **ZP}),
    ("product update missing", "POST", "/admin/products/prod_zcat_missing?fields=id", CA, {"title": "x"}),
    ("variant of a missing product", "POST", "/admin/products/prod_zcat_missing/variants?fields=id", CA,
     {"title": "X", "options": {"Size": "One", "Color": "Red"},
      "prices": [{"currency_code": "eur", "amount": 1}]}),
])

# The product, inventory item and order exports (rust/app/src/admin/exports.rs). A started export
# answers a new transaction id and writes its file, notification and events in the background, so
# every export rustdusa answers is checked by scenarios/exports.json (files compared). Recorded
# here: the requests that are the same on every run, all forwarded (validation errors of queries
# rustdusa does not read), and the answers to other methods. Queries Medusa accepts (an unknown
# key on the product and order exports, `fields=__proto__`) start an export whose writes land
# after the answer, so they are left out. Named zzzzzzzzzz- to record after every other file;
# nothing here writes.
write("zzzzzzzzzz-exports.jsonl", [
    ("inventory export unknown query", "POST", "/admin/inventory-items/export?nope=1", MFA, None),
    ("order export bad offset", "POST", "/admin/orders/export?offset=x", MFA, {}),
    ("product export get", "GET", "/admin/products/export", MFA, None),
    ("order export get", "GET", "/admin/orders/export", MFA, None),
    ("inventory export get", "GET", "/admin/inventory-items/export", MFA, None),
    ("customer export unknown query", "POST", "/admin/customers/export?nope=1", MFA, {}),
])

# --- Batch 8: customers, inventory and logistics depth (rust/app/src/inventory_depth.rs) --------
# Filters the list routes now take (`$re`, indexed and comma-split arrays, `booleanString` in any
# case, the filters of customer groups, addresses, return and refund reasons, regions, tax regions
# and shipping profiles), the 400 of one filter of a refused shape, an `order` on a joined root
# with no ties, a session cookie not signed with the secret, and errors answered from the
# database or the module before anything is written (no case here writes). Named with ten z to
# record after every other file.
INV_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
INV_ITEM = sql("select inventory_item_id from inventory_level where deleted_at is null "
               "order by inventory_item_id limit 1")
INV_REFUND = first("refund_reason")
write("zzzzzzzzzz-inventory.jsonl", [
    ("customers has account upper", "GET", "/admin/customers?has_account=TRUE&fields=id,email", INV_ADMIN, None),
    ("customers email comma list", "GET",
     "/admin/customers?email[]=ana@example.com,nobody@example.com&fields=id,email", INV_ADMIN, None),
    ("customers id regexp anchored", "GET", f"/admin/customers?id[$re]=^{V['CUSTOMER']}$&fields=id", INV_ADMIN, None),
    ("customers indexed ids", "GET",
     f"/admin/customers?id[1]=cus_none&id[0]={V['CUSTOMER']}&fields=id", INV_ADMIN, None),
    ("customers first name operator", "GET", "/admin/customers?first_name[$like]=An%25", INV_ADMIN, None),
    ("customers with deleted number", "GET", "/admin/customers?with_deleted=1", INV_ADMIN, None),
    ("customers two bad filters", "GET", "/admin/customers?has_account=x&with_deleted=x", INV_ADMIN, None),
    ("customers unsigned cookie", "GET", "/admin/customers?fields=id&limit=1",
     {**INV_ADMIN, "cookie": "connect.sid=s%3Anothing.bad"}, None),
    ("customer addresses search", "GET", f"/admin/customers/{V['CUSTOMER']}/addresses?q=platz&fields=id,city",
     INV_ADMIN, None),
    ("customer groups search", "GET", "/admin/customer-groups?q=zz-nothing&fields=id,name", INV_ADMIN, None),
    ("customer groups names", "GET", "/admin/customer-groups?name[]=VIP&fields=id", INV_ADMIN, None),
    ("return reasons search", "GET", "/admin/return-reasons?q=zz-nothing&fields=id", INV_ADMIN, None),
    ("refund reasons by id", "GET", f"/admin/refund-reasons?id[]={INV_REFUND}&fields=id,code", INV_ADMIN, None),
    ("regions by name", "GET", "/admin/regions?name=Europe&fields=id,name", INV_ADMIN, None),
    ("regions search", "GET", "/admin/regions?q=zz-nothing&fields=id", INV_ADMIN, None),
    ("tax regions countries in", "GET",
     "/admin/tax-regions?country_code[$in][]=de&country_code[$in][]=dk&fields=id,country_code&order=country_code",
     INV_ADMIN, None),
    ("tax regions search", "GET", "/admin/tax-regions?q=zz-nothing&fields=id", INV_ADMIN, None),
    ("shipping profiles by name", "GET",
     "/admin/shipping-profiles?name=Default%20Shipping%20Profile&fields=id,name", INV_ADMIN, None),
    ("shipping profiles search", "GET", "/admin/shipping-profiles?q=x&fields=id", INV_ADMIN, None),
    ("stock locations order", "GET", "/admin/stock-locations?order=-created_at&fields=id", INV_ADMIN, None),
    ("refund reason update missing", "POST", "/admin/refund-reasons/refr_none", INV_ADMIN, {"label": "x"}),
    ("return reason update missing", "POST", "/admin/return-reasons/rr_none", INV_ADMIN,
     {"value": "x", "label": "x"}),
    ("return reason delete missing", "DELETE", "/admin/return-reasons/rr_none", INV_ADMIN, None),
    ("customer group delete missing", "DELETE", "/admin/customer-groups/cusgroup_none", INV_ADMIN, None),
    ("inventory item update missing", "POST", "/admin/inventory-items/iitem_none", INV_ADMIN, {"title": "x"}),
    ("inventory level delete unknown", "DELETE",
     f"/admin/inventory-items/{INV_ITEM}/location-levels/sloc_none", INV_ADMIN, None),
    ("inventory level update unknown", "POST",
     f"/admin/inventory-items/{INV_ITEM}/location-levels/sloc_none", INV_ADMIN, {"stocked_quantity": 1}),
    ("tax rate missing region", "POST", "/admin/tax-rates", INV_ADMIN,
     {"tax_region_id": "txreg_none", "code": "ZZ", "name": "ZZ"}),
    ("tax rate rule missing rate", "POST", "/admin/tax-rates/txr_none/rules", INV_ADMIN,
     {"reference": "product", "reference_id": "prod_none"}),
    ("tax region no provider", "POST", "/admin/tax-regions", INV_ADMIN, {"country_code": "zz"}),
    ("refund reason unknown key", "POST", "/admin/refund-reasons", INV_ADMIN, {"label": "x", "code": "x", "y": 1}),
    ("region unknown countries", "POST", "/admin/regions", INV_ADMIN,
     {"name": "ZZ", "currency_code": "usd", "countries": ["zz", "zy"]}),
    ("zone of a missing set", "POST", "/admin/fulfillment-sets/fuset_none/service-zones/serzo_none",
     INV_ADMIN, {"name": "x"}),
])

# --- Batch 8: order change confirmations (rust/app/src/order_changes.rs and the claims,
# exchanges, returns and order edit routes) -----------------------------------------------------
# The zod 400s of the order change writes (bodies and the AdminGetOrdersOrderParams query), the
# refusals with a plain `fields` query (Medusa validates it, then refuses before it reads it; the
# order edit routes read no query at all), the begin of a claim, an exchange or a return on the
# fixture's order while the claim zzzzzzzzz-order-core leaves open is still active (Medusa writes
# the owner, refuses, and its compensation deletes the row: only the display_id sequence value is
# spent), and the admin preview's query 400 and 404. Named zzzzzzzzzz- (ten z) to record after
# every other file. Nothing here writes a row.
CA = {"authorization": "Bearer " + jwt(admin_claims)}
cm = "/admin/claims/claim_missing"
xm = "/admin/exchanges/oexc_missing"
rm = "/admin/returns/ret_missing"
em = "/admin/order-edits/order_missing"
write("zzzzzzzzzz-confirm.jsonl", [
    # claims
    ("claim begin metadata list", "POST", "/admin/claims", CA,
     {"type": "refund", "order_id": "order_missing", "metadata": [1]}),
    ("claim begin reason number", "POST", "/admin/claims", CA,
     {"type": "replace", "order_id": "order_missing", "reason_id": 4}),
    ("claim begin unknown query", "POST", "/admin/claims?limit=1", CA, {"type": "refund", "order_id": "order_missing"}),
    ("claim items quantity string", "POST", cm + "/claim-items", CA, {"items": [{"id": "ordli_1", "quantity": "1"}]}),
    ("claim item action unknown key", "POST", cm + "/claim-items/ordchact_missing", CA, {"reason": "other"}),
    ("claim inbound item action unknown key", "POST", cm + "/inbound/items/ordchact_missing", CA, {"location_id": "x"}),
    ("claim inbound shipping missing option", "POST", cm + "/inbound/shipping-method", CA, {"description": "d"}),
    ("claim inbound shipping action amount string", "POST", cm + "/inbound/shipping-method/ordchact_missing", CA,
     {"custom_amount": "5"}),
    ("claim outbound items unit price string", "POST", cm + "/outbound/items", CA,
     {"items": [{"variant_id": "variant_1", "quantity": 1, "unit_price": "2"}]}),
    ("claim outbound item action unknown key", "POST", cm + "/outbound/items/ordchact_missing", CA, {"unit_price": 1}),
    ("claim outbound shipping action metadata list", "POST", cm + "/outbound/shipping-method/ordchact_missing", CA,
     {"metadata": [1]}),
    ("claim cancel unknown key", "POST", cm + "/cancel", CA, {"reason": "x"}),
    ("claim cancel unknown query", "POST", cm + "/cancel?limit=1&offset=0", CA, {}),
    ("claim cancel missing with fields", "POST", cm + "/cancel?fields=id,status", CA, {}),
    ("claim items missing with fields", "POST", cm + "/claim-items?fields=id", CA,
     {"items": [{"id": "ordli_1", "quantity": 1}]}),
    ("claim begin with a change in progress", "POST", "/admin/claims", CA,
     {"type": "refund", "order_id": "${ORDER}", "description": "again"}),
    ("claim begin fields with a change in progress", "POST", "/admin/claims?fields=id,type", CA,
     {"type": "replace", "order_id": "${ORDER}"}),
    ("claim begin missing order with fields", "POST", "/admin/claims?fields=id", CA,
     {"type": "replace", "order_id": "order_missing", "metadata": None}),
    # exchanges
    ("exchange begin metadata list", "POST", "/admin/exchanges", CA, {"order_id": "order_missing", "metadata": ["a"]}),
    ("exchange begin order number", "POST", "/admin/exchanges", CA, {"order_id": 5}),
    ("exchange inbound item action unknown key", "POST", xm + "/inbound/items/ordchact_missing", CA,
     {"description": "x"}),
    ("exchange inbound shipping missing option", "POST", xm + "/inbound/shipping-method", CA, {}),
    ("exchange inbound shipping action note number", "POST", xm + "/inbound/shipping-method/ordchact_missing", CA,
     {"internal_note": 1}),
    ("exchange outbound items not a list", "POST", xm + "/outbound/items", CA, {"items": "x"}),
    ("exchange cancel unknown key", "POST", xm + "/cancel", CA, {"note": "x"}),
    ("exchange inbound items missing with fields", "POST", xm + "/inbound/items?fields=id", CA,
     {"items": [{"id": "ordli_1", "quantity": 1}]}),
    ("exchange begin with a change in progress", "POST", "/admin/exchanges", CA,
     {"order_id": "${ORDER}", "internal_note": "again"}),
    ("exchange begin fields with a change in progress", "POST", "/admin/exchanges?fields=id", CA,
     {"order_id": "${ORDER}"}),
    # returns
    ("return begin location number", "POST", "/admin/returns", CA, {"order_id": "order_missing", "location_id": 1}),
    ("return update metadata string", "POST", rm, CA, {"metadata": "m"}),
    ("return request item action unknown key", "POST", rm + "/request-items/ordchact_missing", CA, {"x": 1}),
    ("return shipping action amount string", "POST", rm + "/shipping-method/ordchact_missing", CA,
     {"custom_amount": "1"}),
    ("return confirm notification string", "POST", rm + "/request", CA, {"no_notification": "no"}),
    ("return cancel unknown key", "POST", rm + "/cancel", CA, {"reason": "x"}),
    ("return receive unknown key", "POST", rm + "/receive", CA, {"items": []}),
    ("return receive confirm notification number", "POST", rm + "/receive/confirm", CA, {"no_notification": 1}),
    ("return receive items not a list", "POST", rm + "/receive-items", CA, {"items": {}}),
    ("return receive item action quantity string", "POST", rm + "/receive-items/ordchact_missing", CA,
     {"quantity": "2"}),
    ("return dismiss items quantity zero", "POST", rm + "/dismiss-items", CA, {"items": [{"id": "ordli_1", "quantity": 0}]}),
    ("return dismiss item action unknown key", "POST", rm + "/dismiss-items/ordchact_missing", CA, {"reason_id": "x"}),
    ("return request items missing with fields", "POST", rm + "/request-items?fields=id", CA,
     {"items": [{"id": "ordli_1", "quantity": 1}]}),
    ("return begin missing order with fields", "POST", "/admin/returns?fields=id,status", CA, {"order_id": "order_missing"}),
    ("return begin fields with a change in progress", "POST", "/admin/returns?fields=id", CA,
     {"order_id": "${ORDER}", "description": "again"}),
    ("return begin with a change in progress", "POST", "/admin/returns", CA, {"order_id": "${ORDER}"}),
    # order edits (no query validator: any query string is ignored)
    ("order edit begin missing order id", "POST", "/admin/order-edits", CA, {"description": "d"}),
    ("order edit begin metadata list", "POST", "/admin/order-edits", CA, {"order_id": "order_missing", "metadata": [1]}),
    ("order edit add items without variant", "POST", em + "/items", CA, {"items": [{"quantity": 1}]}),
    ("order edit item action unknown key", "POST", em + "/items/ordchact_missing", CA, {"metadata": {}}),
    ("order edit item quantity missing", "POST", em + "/items/item/ordli_1", CA, {}),
    ("order edit shipping missing option", "POST", em + "/shipping-method", CA, {"custom_amount": 1}),
    ("order edit shipping action amount string", "POST", em + "/shipping-method/ordchact_missing", CA,
     {"custom_amount": "1"}),
    ("order edit request unknown key", "POST", em + "/request", CA, {"notify": True}),
    ("order edit request missing order with a query", "POST", em + "/request?x=1", CA, {}),
    ("order edit confirm missing order with fields", "POST", em + "/confirm?fields=id", CA, None),
    ("order edit begin with a change in progress and a query", "POST", "/admin/order-edits?fields=id", CA,
     {"order_id": "${ORDER}"}),
    ("order change carry over missing", "POST", "/admin/order-changes/ordch_missing", CA,
     {"carry_over_promotions": False, "internal_note": "x"}),
    # the admin preview
    ("preview missing order with fields", "GET", "/admin/orders/order_missing/preview?fields=id", CA, None),
    ("preview two unknown query keys", "GET", "/admin/orders/${ORDER}/preview?limit=1&offset=0", CA, None),
    ("preview missing order version", "GET", "/admin/orders/order_missing/preview?version=1", CA, None),
])

# --- Batch 8: pricing, promotions and admin orders past their first cases ---------------------
# (rust/app/src/admin_pricing/pricing_depth.rs, admin/order_refusals.rs, the validation of the
# campaign, price list, transfer and fulfillment bodies, the list filters of promotions and
# campaigns). Named zzzzzzzzzz- to record after every other file. Nothing here writes rows: the
# refusals end before any write and the empty rules batch only publishes its event; the ids are
# the fixture's (promotions by code) or ids nobody has.
PR_ADMIN = {"authorization": "Bearer " + jwt(admin_claims)}
V["PR_PCT"] = sql("select id from promotion where code = 'PCT10'")
V["PR_ORDER15"] = sql("select id from promotion where code = 'ORDER15'")
V["PR_EACH"] = sql("select id from promotion where code = 'FIX5EACH'")
V["PR_PRODUCT"] = sql(f"select product_id from product_variant where id = '{V['VARIANT']}'")
pp, pc, pl, po = "/admin/promotions", "/admin/campaigns", "/admin/price-lists", "/admin/orders"
write("zzzzzzzzzz-pricing.jsonl", [
    # Campaigns: the validator's 400s and the not founds read before the workflow
    ("campaign create no name", "POST", pc, PR_ADMIN, {"campaign_identifier": "ZZ-PR-1"}),
    ("campaign create unknown key", "POST", pc, PR_ADMIN, {"name": "x", "campaign_identifier": "ZZ-PR-2", "zz": 1}),
    ("campaign create bad budget type", "POST", pc, PR_ADMIN, {"name": "x", "campaign_identifier": "ZZ-PR-3", "budget": {"type": "nope"}}),
    ("campaign update missing", "POST", pc + "/procamp_zz_missing", PR_ADMIN, {"name": "y", "description": None}),
    ("campaign update missing fields", "POST", pc + "/procamp_zz_missing?fields=id,name", PR_ADMIN, {"name": "y"}),
    ("campaign update unknown key", "POST", pc + "/procamp_zz_missing", PR_ADMIN, {"zz": 1}),
    ("campaign promotions missing remove", "POST", pc + "/procamp_zz_missing/promotions", PR_ADMIN, {"remove": ["${PR_PCT}"]}),
    ("campaign promotions missing both", "POST", pc + "/procamp_zz_missing/promotions", PR_ADMIN, {"add": ["promo_zz"], "remove": ["${PR_PCT}"]}),
    ("campaign promotions bad body", "POST", pc + "/procamp_zz_missing/promotions", PR_ADMIN, {"add": "x"}),
    ("campaigns q nothing", "GET", pc + "?q=zz-no-campaign&fields=id,name", PR_ADMIN, None),
    ("campaigns identifier nothing", "GET", pc + "?campaign_identifier=ZZ-NONE&fields=id", PR_ADMIN, None),
    ("campaigns budget filter", "GET", pc + "?budget[currency_code]=eur", PR_ADMIN, None),
    # Promotions: update of a missing one, the create refusals, the list's q and fields
    ("promotion update missing", "POST", pp + "/promo_zz_missing", PR_ADMIN, {"limit": 3}),
    ("promotion update missing fields", "POST", pp + "/promo_zz_missing?fields=id,code", PR_ADMIN, {"code": "ZZ"}),
    ("promotion create percentage zero", "POST", pp, PR_ADMIN, {"code": "ZZ-PR-ZERO", "type": "standard", "application_method": {"type": "percentage", "target_type": "items", "allocation": "across", "value": 0}}),
    ("promotion create percentage over", "POST", pp, PR_ADMIN, {"code": "ZZ-PR-OVER", "type": "standard", "application_method": {"type": "percentage", "target_type": "order", "value": 101}}),
    ("promotion create code taken", "POST", pp + "?fields=id", PR_ADMIN, {"code": "PCT10", "type": "standard", "application_method": {"type": "fixed", "target_type": "order", "value": 3, "currency_code": "eur"}}),
    ("promotion create code taken bad value", "POST", pp, PR_ADMIN, {"code": "PCT10", "type": "standard", "application_method": {"type": "percentage", "target_type": "order", "value": 500}}),
    ("promotions q", "GET", pp + "?q=pct1&fields=id,code", PR_ADMIN, None),
    ("promotions q nothing", "GET", pp + "?q=zz-no-code&fields=id", PR_ADMIN, None),
    ("promotions code filter", "GET", pp + "?code=ORDER15&fields=id,code,status", PR_ADMIN, None),
    ("promotions id list star", "GET", pp + "?id[]=${PR_PCT}&id[]=${PR_EACH}&fields=*", PR_ADMIN, None),
    ("promotions currency filter", "GET", pp + "?application_method[currency_code]=eur", PR_ADMIN, None),
    # Rules batches before any write
    ("rules batch missing promotion delete", "POST", pp + "/promo_zz_missing/rules/batch", PR_ADMIN, {"delete": ["prorul_zz"]}),
    ("target rules batch missing promotion create", "POST", pp + "/promo_zz_missing/target-rules/batch", PR_ADMIN, {"create": [{"attribute": "items.product.id", "operator": "in", "values": ["prod_zz"]}]}),
    ("buy rules batch missing promotion empty", "POST", pp + "/promo_zz_missing/buy-rules/batch", PR_ADMIN, {}),
    ("target rules batch empty", "POST", pp + "/${PR_PCT}/target-rules/batch", PR_ADMIN, {"create": [], "delete": []}),
    ("buy rules batch on a standard promotion", "POST", pp + "/${PR_EACH}/buy-rules/batch", PR_ADMIN, {"create": [{"attribute": "items.product.id", "operator": "in", "values": ["${PR_PRODUCT}"]}]}),
    ("rules batch empty attributes", "POST", pp + "/${PR_ORDER15}/rules/batch", PR_ADMIN, {"create": [{"attribute": "", "operator": "eq", "values": "eur"}, {"attribute": "", "operator": "in", "values": []}]}),
    ("rules batch query", "POST", pp + "/${PR_PCT}/rules/batch?fields=id", PR_ADMIN, {}),
    # Rules of a type, and rule value options
    ("buy rules underscored", "GET", pp + "/${PR_PCT}/buy_rules", PR_ADMIN, None),
    ("target rules underscored missing promotion", "GET", pp + "/promo_zz_missing/target_rules?promotion_type=standard", PR_ADMIN, None),
    ("target rules underscored fields", "GET", pp + "/${PR_PCT}/target_rules?fields=id", PR_ADMIN, None),
    ("rules unknown query key", "GET", pp + "/${PR_PCT}/rules?promotion_type=standard&zz=1", PR_ADMIN, None),
    ("rule values products page", "GET", pp + "/rule-value-options/target-rules/product?limit=2&offset=1", PR_ADMIN, None),
    ("rule values product by id", "GET", pp + "/rule-value-options/rules/product?value=${PR_PRODUCT}", PR_ADMIN, None),
    ("rule values currency q", "GET", pp + "/rule-value-options/rules/currency_code?q=dol&limit=3", PR_ADMIN, None),
    ("rule values country empty value", "GET", pp + "/rule-value-options/rules/country?value=", PR_ADMIN, None),
    ("rule values product empty value", "GET", pp + "/rule-value-options/target-rules/product?value=", PR_ADMIN, None),
    ("rule values tag empty value", "GET", pp + "/rule-value-options/target-rules/product_tag?value=", PR_ADMIN, None),
    # Price lists: the validator's 400s, the route's own 400 and the not founds
    ("price list create no title", "POST", pl, PR_ADMIN, {"description": "x"}),
    ("price list create bad status", "POST", pl, PR_ADMIN, {"title": "x", "description": "x", "status": "nope"}),
    ("price list update missing", "POST", pl + "/plist_zz_missing", PR_ADMIN, {"title": "y", "status": "draft"}),
    ("price list update missing fields", "POST", pl + "/plist_zz_missing?fields=id", PR_ADMIN, {"description": "y"}),
    ("price list update unknown key", "POST", pl + "/plist_zz_missing", PR_ADMIN, {"zz": 1}),
    ("prices batch missing list create", "POST", pl + "/plist_zz_missing/prices/batch", PR_ADMIN, {"create": [{"variant_id": "${VARIANT}", "amount": 5, "currency_code": "eur"}]}),
    ("prices batch missing list delete", "POST", pl + "/plist_zz_missing/prices/batch", PR_ADMIN, {"delete": ["price_zz_missing"], "update": []}),
    # Not recordable: a variant without a price set races the list's 404 in Medusa's parallel
    # branches (400 or 404 from one run to the next).
    ("prices batch bad price", "POST", pl + "/plist_zz_missing/prices/batch", PR_ADMIN, {"create": [{"variant_id": "${VARIANT}", "currency_code": "eur"}]}),
    ("price list products missing list", "POST", pl + "/plist_zz_missing/products", PR_ADMIN, {"remove": ["${PR_PRODUCT}"]}),
    ("price list products empty remove fields", "POST", pl + "/plist_zz_missing/products?fields=id", PR_ADMIN, {"remove": []}),
    ("price list products unknown key", "POST", pl + "/plist_zz_missing/products", PR_ADMIN, {"add": []}),
    ("price list prices ordered empty", "GET", pl + "/plist_zz_missing/prices?order=-created_at", PR_ADMIN, None),
    ("price list prices ordered unknown column", "GET", pl + "/plist_zz_missing/prices?order=zz", PR_ADMIN, None),
    # Admin orders: the detail's 404, the list's sales channel, transfer and fulfillment refusals
    ("order missing", "GET", po + "/order_zz_missing", PR_ADMIN, None),
    ("order missing fields", "GET", po + "/order_zz_missing?fields=id,status", PR_ADMIN, None),
    ("order missing version", "GET", po + "/order_zz_missing?version=1", PR_ADMIN, None),
    ("orders sales channel nothing", "GET", po + "?sales_channel_id[]=sc_zz_missing&fields=id", PR_ADMIN, None),
    ("orders sales channel string", "GET", po + "?sales_channel_id=sc_zz_missing", PR_ADMIN, None),
    ("transfer missing order", "POST", po + "/order_zz_missing/transfer", PR_ADMIN, {"customer_id": "${CUSTOMER}"}),
    ("transfer missing customer", "POST", po + "/${ORDER}/transfer", PR_ADMIN, {"customer_id": "cus_zz_missing", "description": "x"}),
    ("transfer to a guest", "POST", po + "/${ORDER}/transfer?fields=id", PR_ADMIN, {"customer_id": "${GUEST}"}),
    ("transfer to a guest version", "POST", po + "/${ORDER}/transfer?version=2", PR_ADMIN, {"customer_id": "${GUEST}", "update_order_email": True}),
    ("transfer bad version", "POST", po + "/${ORDER}/transfer?version=x", PR_ADMIN, {"customer_id": "${GUEST}"}),
    ("transfer unknown key", "POST", po + "/${ORDER}/transfer", PR_ADMIN, {"customer_id": "${GUEST}", "zz": 1}),
    ("transfer guest bad email", "POST", po + "/${ORDER}/transfer/guest", PR_ADMIN, {"email": "zz"}),
    ("fulfillment missing order", "POST", po + "/order_zz_missing/fulfillments", PR_ADMIN, {"items": [{"id": "ordli_zz", "quantity": 1}], "no_notification": True}),
    ("fulfillment items string", "POST", po + "/order_zz_missing/fulfillments", PR_ADMIN, {"items": ""}),
    ("fulfillment bad quantity", "POST", po + "/order_zz_missing/fulfillments", PR_ADMIN, {"items": [{"id": "ordli_zz", "quantity": "1"}]}),
])

# ---------------------------------------------------------------------------------------------
# Successful catalog writes in depth (rust/app/src/admin_catalog/product_depth.rs): product
# creations with their own columns, tags, categories, images, and variant codes, dimensions,
# metadata and ranks. Named zzzzzzzzzzz- (eleven z) to record after every earlier file; each case
# creates its own draft product (`zc9-...` handles, `ZC9-...` codes). The tags and categories named
# here have no metadata (the ORM rewrites a loaded tag that has some: scenarios/catalog-writes-depth
# .json covers it, so no fixture row changes here). Updates of the products need ids no input can
# name: the scenario chains them.
C9 = {"authorization": "Bearer " + jwt(admin_claims)}
V["C9_TAG"] = sql("select id from product_tag where value = 'summer'")
V["C9_TAG2"] = sql("select id from product_tag where value = 'unused'")
V["C9_CAT"] = sql("select id from product_category where handle = 'shirts'")
V["C9_CAT2"] = sql("select id from product_category where handle = 'merch'")
V["C9_TYPE"] = sql("select id from product_type where value = 'Accessory'")
V["C9_COLLECTION"] = sql("select id from product_collection where handle = 'basics'")
C9_OPTION = [{"title": "Size", "values": ["One"]}]


def c9_variant(**extra):
    return {"title": "One", "options": {"Size": "One"}, "prices": [{"currency_code": "eur", "amount": 9}], **extra}


write("zzzzzzzzzzz-catalog.jsonl", [
    ("product with columns tags categories images", "POST", "/admin/products", C9,
     {"title": "ZC9 Full", "tags": [{"id": "${C9_TAG}"}], "categories": [{"id": "${C9_CAT}"}],
      "type_id": "${C9_TYPE}", "collection_id": "${C9_COLLECTION}",
      "images": [{"url": "https://zc9.test/a.png"}, {"url": "https://zc9.test/b.png"}],
      "metadata": {"k": "v", "n": 2, "nested": {"a": [1, "b"]}}, "weight": 120, "length": 3, "height": 4,
      "width": 5, "hs_code": "HS-ZC9", "mid_code": "MID", "origin_country": "pe", "material": "clay",
      "discountable": False, "external_id": "ext-zc9", "subtitle": "Sub",
      "options": C9_OPTION,
      "variants": [c9_variant(sku="ZC9-FULL", ean="9900001", upc="9900002", barcode="ZC9-B", weight=7,
                              length=1, height=2, width=3, hs_code="VHS", mid_code="VMID", origin_country="it",
                              material="m", metadata={"v": 1}, variant_rank=3)],
      "sales_channels": [{"id": "${SALES_CHANNEL}"}], "shipping_profile_id": "${SHIPPING_PROFILE}"}),
    ("gift card thumbnail images empty metadata", "POST",
     "/admin/products?fields=id,handle,is_giftcard,discountable,thumbnail,*images,metadata", C9,
     {"title": "ZC9 Gift", "is_giftcard": True, "thumbnail": "https://zc9.test/th.png",
      "images": [{"url": "https://zc9.test/g.png"}], "metadata": {},
      "options": C9_OPTION, "variants": [c9_variant(manage_inventory=False)]}),
    ("first image as thumbnail", "POST", "/admin/products?fields=id,thumbnail,*images", C9,
     {"title": "ZC9 Thumb", "thumbnail": None, "images": [{"url": "https://zc9.test/t1.png"}],
      "options": C9_OPTION, "variants": [c9_variant(manage_inventory=False)]}),
    ("variant codes unmanaged", "POST", "/admin/products?fields=id,*variants", C9,
     {"title": "ZC9 Codes", "options": C9_OPTION,
      "variants": [c9_variant(sku="ZC9-CODES", manage_inventory=False, upc="9900003", barcode=None,
                              metadata=None, width=10)]}),
    ("variant default item copies", "POST", "/admin/products?fields=id,*variants.inventory_items", C9,
     {"title": "ZC9 Item", "options": C9_OPTION,
      "variants": [c9_variant(sku="ZC9-ITEM", weight=11, origin_country="cl", material="tin", hs_code="IHS")]}),
    ("two tags and two categories", "POST", "/admin/products?fields=id,*tags,*categories", C9,
     {"title": "ZC9 Lists", "tags": [{"id": "${C9_TAG}"}, {"id": "${C9_TAG2}"}],
      "categories": [{"id": "${C9_CAT}"}, {"id": "${C9_CAT2}"}],
      "options": C9_OPTION, "variants": [c9_variant(manage_inventory=False)]}),
    ("type and collection cleared", "POST", "/admin/products?fields=id,type_id,collection_id,*type,*collection", C9,
     {"title": "ZC9 Plain", "type_id": None, "collection_id": None, "external_id": None,
      "options": C9_OPTION, "variants": [c9_variant(manage_inventory=False)]}),
    ("fractional weight (Medusa)", "POST", "/admin/products?fields=id,weight", C9,
     {"title": "ZC9 Fraction", "weight": 2.5, "options": C9_OPTION, "variants": [c9_variant(manage_inventory=False)]}),
    ("product read after", "GET",
     "/admin/products?handle=zc9-full&fields=id,handle,thumbnail,*images,*tags,*categories,weight,metadata", C9, None),
])
