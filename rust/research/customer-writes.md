# Customer account writes

What Medusa 2.23.1 does for the customer writes of the Store API, and what rustdusa answers.
Ported in `rust/app/src/store/customer_writes.rs`; checked by `scenarios/customer-writes.json`
(and `customer-account.json`) and the cases of `rust/inputs/zzz-customer-writes.jsonl`.

Sources (under `reference/node_modules/@medusajs/`):
- `medusa/dist/api/store/customers/{route,middlewares,validators,query-config,helpers}.js`,
  `me/route.js`, `me/addresses/route.js`, `me/addresses/[address_id]/route.js`
- `core-flows/dist/customer/workflows/{create-customer-account,create-customers,update-customers,
  create-addresses,update-addresses,delete-addresses}.js` and their steps
  (`validate-customer-account-creation`, `create-customers`, `update-customers`,
  `create-addresses`, `update-addresses`, `delete-addresses`,
  `maybe-unset-default-{shipping,billing}-addresses`, `utils/unset-address-for-{create,update}`),
  `core-flows/dist/auth/steps/set-auth-app-metadata.js`
- `customer/dist/models/{customer,address}.js`, `customer/dist/services/customer-module.js`
- `utils/dist/modules-sdk/medusa-internal-service.js` (`update`: selector, `mergeMetadata`),
  `medusa-service.js` (`interceptEntityMutationEvents`), `event-builder-factory.js`,
  `dal/mikro-orm/mikro-orm-repository.js` (`update` = `assign` + flush)
- `framework/dist/http/middlewares/authenticate-middleware.js` (`allowUnregistered`),
  `framework/dist/zod/zod-helpers.js` (bodies are validated with `.strict()`)

## Routes

| Route | Middlewares | Workflow | Answer |
|---|---|---|---|
| `POST /store/customers` | `authenticate("customer", session/bearer, allowUnregistered)`, `StoreCreateCustomer`, customer query config | `createCustomerAccountWorkflow` | `{ customer }` |
| `POST /store/customers/me` | `authenticate`, `StoreUpdateCustomer`, customer query config | `updateCustomersWorkflow` (selector `{id}`) | `{ customer }` |
| `POST /store/customers/me/addresses` | `authenticate`, `StoreCreateCustomerAddress`, customer query config | `createCustomerAddressesWorkflow` | `{ customer }` |
| `POST /store/customers/me/addresses/:id` | same body validator | `validateCustomerAddress`, `updateCustomerAddressesWorkflow` (selector `{id, customer_id}`) | `{ customer }` |
| `DELETE /store/customers/me/addresses/:id` | customer query config | `validateCustomerAddress`, `deleteCustomerAddressesWorkflow` | `{ id: <customer id>, object: "address", deleted: true, parent: customer }` |

Every answer is `refetchCustomer(id, fields)`: the customer with the request's `fields` merged into
the defaults (`id, email, company_name, first_name, last_name, phone, metadata, has_account,
deleted_at, created_at, updated_at, *addresses`; `orders` is allowed and lives in another module).
The address routes answer the *customer*, not the address, and the deletion's `id` is the
customer's id (a quirk kept as is).

Bodies: zod objects made `.strict()` by Medusa's validator, so an unknown key is a 400. All fields
are `string().nullish()`; `metadata` is `record(string, unknown).nullish()`; the address flags are
`boolean().optional()`; the creation's `email` is `string().email().nullish()`.

## createCustomerAccountWorkflow

1. `validateCustomerAccountCreation`:
   - no email: 400 `Email is required to create a customer`;
   - with an auth identity: its provider identities' emails (`normalizeString` = trim + lower case
     of `entity_id` for `emailpass` or anything that looks like an email, and of
     `user_metadata.email` when it is a string). When there is any, the body's email (normalized)
     must be one of them, else 401 `The customer's email must match the email of the authenticated
     identity`;
   - `listCustomers({ email })` (exact match, live rows): if one has an account → 422
     `Customer with this email already has an account`. A guest (`has_account: false`) with the
     same email does **not** stop it: a second customer row is created (the unique index is on
     `(email, has_account)` where `deleted_at is null`).
2. `createCustomersWorkflow`: `createCustomers` with the body and `has_account: !!authIdentityId`
   (always `true` here). Columns not in the body are null; `created_by` null. Events:
   `customer.customer.created` (the module's, through the MikroORM subscriber) and
   `customer.created` (the workflow's `emitEventStep`, one event per created customer).
3. `setAuthAppMetadataStep`: `app_metadata.customer_id = <id>` on the auth identity (the rest of
   `app_metadata` kept). Throws when the key is already defined (`isDefined`, so `null` counts).
   The auth module's `updateAuthIdentities` publishes **no** event (checked: no `auth.*` event
   reaches the bus). `updated_at` changes.
4. The route throws 400 `Request already authenticated as a customer.` when the token has an actor.

## updateCustomersWorkflow

`updateCustomersStep` → `updateCustomers({id}, body)` → internal `update` with a selector: lists the
customer, merges `metadata` with `mergeMetadata` when it is "present" (a non-empty object: the
customer's keys, then the new ones, a value of `""` deletes its key, no deep merge), then
`assign(entity, update, { mergeObjectProperties: true })` and flush. MikroORM writes only when a
value changed; `updated_at` is set then. `customer.customer.updated` comes from the subscriber, so
only on a real change; `customer.updated` is the workflow's and is published **always** (an update
that changes nothing publishes it alone). `null` writes null. `metadata: {}` or `null` is assigned,
not merged.

## Addresses

- `createCustomerAddressesWorkflow`: in parallel `maybeUnsetDefaultShippingAddressesStep` and
  `...Billing...` (`unsetForCreate`: for the customers whose new address sets the flag, every live
  address with the flag gets `false`), then `createCustomerAddresses`. Events: one
  `customer.customer-address.updated` per unset address, then `customer.customer-address.created`.
  With no flag set, the steps filter by `customer_id IN ()`: nothing.
- `updateCustomerAddressesWorkflow`: the same two steps with `unsetForUpdate` (only when the
  body's flag is truthy: every live address of that customer with the flag, **the updated address
  itself included**, is set to `false`), then `updateCustomerAddresses({id, customer_id}, body)`
  with the same metadata merge and change detection as customers. Setting a flag an address
  already has therefore writes it twice: two `customer.customer-address.updated` for the same id
  (checked in the scenario). An update that changes nothing writes and publishes nothing.
- `deleteCustomerAddressesWorkflow`: `deleteCustomerAddresses(ids)` is a **hard** delete
  (`DELETE`), with `customer.customer-address.deleted`.
- `validateCustomerAddress`: `customer_address` with `{id, customer_id}` (live); missing or another
  customer's → 404 `Address with id: <id> was not found`, before anything is written.
- No hook (`addressesCreated`...) does anything in the plain Medusa.

Event names come from `buildModuleResourceEventName` (`customer.customer-address.updated`); the
metadata object is `customer_address` (snake case), source `customer`.

## What rustdusa answers

- `POST /store/customers`: an actorless bearer token for `customer` (no MFA), a body of a plain
  email (the same check as `POST /store/carts/:id`) and strings for the other fields; one live
  `emailpass` provider identity whose `entity_id` (ASCII) matches the email case-insensitively and
  no `email` in its `user_metadata`; no customer with that email and an account; an identity with
  no `customer_id` key. Customer insert and identity update in one transaction that locks the
  identity row.
- `POST /store/customers/me`: strings or `null` for the four text fields, a non-empty metadata
  object; declined when nothing would change.
- `POST /store/customers/me/addresses`: strings or `null`, the two flags, metadata (`null` too).
- `POST .../addresses/:id`: the same, metadata only as a non-empty object; the 404 is answered;
  declined when nothing would change.
- `DELETE .../addresses/:id`: no body; the 404 is answered.

For all: no cookie, a valid publishable key, a query of only `fields` that stays within the
customer and its addresses, Medusa's bus configured, a customer without soft-deleted addresses
(the unique indexes on the default flags ignore `deleted_at`, Medusa's lists do not), and an
answer the reader builds for the customer *before* the write (if it then declined after the write,
Medusa's own `GET /store/customers/me` gives the customer). Metadata is accepted only when
`JSON.parse` + zod + `JSON.stringify` would leave it as it is: no `__proto__` key (zod's record
copy turns it into the prototype), no NUL, numbers JavaScript prints the same (`2.0` is written
`2`).

## Left to Medusa

Every error answer of the workflows except the address 404, a token with an actor on creation,
`null` in a creation body, `{}`/`null` metadata on updates, unknown keys, other content types,
`orders` in `fields`, a no-op update, sessions, MFA.
