# Admin writes: customers, groups, users, invites

What Medusa 2.23.1 does for the Admin API writes of customers (and their addresses and group
memberships), customer groups, users and invites, and what rustdusa answers. Ported in
`rust/app/src/admin_customers/writes.rs` and `rust/app/src/admin/users_writes.rs`; checked by
`scenarios/admin-customers.json` (every route chained, ids captured) and the cases of
`rust/inputs/zzzzzz-admin-customers-w.jsonl` (writes on the fixture's two guests and admin user,
the errors and the requests left to Medusa).

Sources (under `reference/node_modules/@medusajs/`):
- `medusa/dist/api/admin/{customers,customer-groups,users,invites}/`: `route.js`, `[id]/route.js`,
  `[id]/addresses/...`, `[id]/customer-groups/route.js`, `[id]/customers/route.js`,
  `[id]/resend/route.js`, `accept/route.js`, `middlewares.js`, `validators.js`,
  `query-config.js`, `helpers.js`; `medusa/dist/api/utils/validators.js` (`createLinkBody`,
  `WithAdditionalData`)
- `core-flows/dist/customer/workflows/{create-customers,update-customers,remove-customer-account,
  delete-customers,create-addresses,update-addresses,delete-addresses}.js` and their steps;
  `core-flows/dist/customer-group/{workflows,steps}/*`; `core-flows/dist/user/workflows/
  {update-users,remove-user-account,delete-users,create-users}.js`; `core-flows/dist/invite/
  {workflows,steps}/*`; `core-flows/dist/auth/steps/{set-auth-app-metadata,delete-auth-identity}.js`
- `customer/dist/models/*`, `customer/dist/services/customer-module.js`;
  `user/dist/services/user-module.js` (`createInvites_`, `refreshInviteTokens_`, `generateToken`,
  `validateInviteToken`), `user/dist/utils` (`getExpiresAt`)
- `utils/dist/modules-sdk/{medusa-service,medusa-internal-service,event-builder-factory}.js`,
  `utils/dist/common/define-config.js` (the user module's options), `utils/dist/auth/token.js`

## Facts (code read, then checked on the plain Medusa: scenario answers, rows and events)

Customers:
- `POST /admin/customers`: `createCustomersWorkflow` with the body and `created_by: actor_id`; the
  customer is a guest (`has_account` defaults to false). Events `customer.customer.created`,
  `customer.created`. A second live guest with the same email breaks the unique index on
  `(email, has_account)` (an error); no email at all is fine (NULLs never collide).
- `POST /admin/customers/:id`: `refetchCustomer(id, ["id"])` first: `404 Customer with id "<id>"
  not found` (with quotes, unlike the GET's). Then `updateCustomersWorkflow` with the selector
  `{ id }`: metadata merged (`mergeMetadata`, `""` deletes a key) when it is a non-empty object,
  assigned otherwise; MikroORM writes only a changed value. `customer.customer.updated` comes from
  the ORM subscriber (only on a change), `customer.updated` from the workflow, **always**: an update
  that changes nothing publishes it alone and writes nothing (checked).
- `DELETE /admin/customers/:id`: `removeCustomerAccountWorkflow`. `deleteCustomersWorkflow` soft
  deletes the customer; `cascades({ delete: ["addresses"] })` soft deletes its live addresses too
  (one `customer.customer-address.deleted` each), while `detach: ["groups"]` leaves the
  memberships live (checked: the `customer_group_customer` row stays with `deleted_at` null).
  Then `customer.deleted`. With `has_account` the workflow also finds the auth identity by
  `app_metadata.customer_id` and deletes it or nulls the key.
- Addresses: the Store API's workflows ([customer-writes.md](customer-writes.md)) on the customer
  of the path, with differences: the create does not look the customer up (an unknown one is a
  foreign key error); the update has **no** `validateCustomerAddress`, so an address of another
  customer updates nothing and answers that customer `200` (checked); the deletion deletes the
  address by id whoever it belongs to and answers `{ id: <address id>, object:
  "customer_address", deleted: true, parent: <customer> }` (the Store's uses the customer id).
- `POST /admin/customers/:id/customer-groups` and `POST /admin/customer-groups/:id/customers`:
  `createLinkBody()` (`add`, `remove`, arrays of strings), then `addCustomerToGroup` (a new
  `customer_group_customer` row, `cusgc_` id, `created_by` and `metadata` null) and
  `removeCustomerFromGroup` (lists the live rows of the pairs, hard deletes them) **in parallel**.
  There is no unique index on the pair: adding it twice makes two rows. Events
  `customer.customer-group-customer.created` / `.deleted`; no workflow event.

Customer groups:
- `POST /admin/customer-groups`: `name` (required string), `metadata`; `created_by: actor_id`.
  Only `customer.customer-group.created`. A live group with the name: `400 Customer group with
  name: <name>, already exists.` (the unique index's message).
- `POST /admin/customer-groups/:id`: `404 Customer group with id "<id>" not found`; update with the
  same merge and change detection; only `customer.customer-group.updated`, on a change.
- `DELETE /admin/customer-groups/:id`: soft delete, `customer.customer-group.deleted`; the
  memberships stay live (`detach` does nothing on a soft delete; checked).

Users:
- `POST /admin/users/:id`: `AdminUpdateUser` (`first_name`, `last_name`, `avatar_url`,
  `metadata`; `.strict()`, so `email` is a 400). `updateUsersWorkflow`: the internal service's
  update by id (a missing user is its 404), same merge; `user.user.updated` on a change,
  `user.updated` always.
- `DELETE /admin/users/:id`: `400 {"type":"not_allowed","message":"A user cannot delete itself"}`
  for the token's own id, before anything. Otherwise `removeUserAccountWorkflow`: unassign RBAC
  roles (none without the module), soft delete (`user.user.deleted`), `removeRemoteLinkStep` for
  `user_id`, `user.deleted`; then the auth identity with `app_metadata.user_id`: when no other key
  of its `app_metadata` is non-null it is **deleted** (`auth.auth-identity.deleted`; provider
  identities go with it by the foreign key's cascade, no event of theirs), else the key is set to
  null.

Invites:
- The user module's options come from `defineConfig`: `jwt_secret: http.jwtSecret`,
  `jwt_options: http.jwtOptions` (undefined in a plain project). `expiresIn` is then
  `DEFAULT_VALID_INVITE_DURATION_SECONDS` (86400, a number).
- `generateToken({ id, email })`: `jsonwebtoken.sign(payload, secret, { expiresIn, jwtid:
  randomUUID() })`: header `{"alg":"HS256","typ":"JWT"}`, claims `id, email, iat, exp, jti`.
  `expires_at` is `new Date(Date.now() + 86400 * 1000)` (milliseconds, computed before the token).
- `POST /admin/invites` (`.strict()`: `email` any string, `roles`, `metadata`):
  `createInvites_` refuses an email a user has (`400 User account for following email(s) already
  exist: ...`); a live invite with the email breaks its unique index (`400 Invite with email: <e>,
  already exists.`). Events: `user.invite.created` (ORM), `user.user.invite.token_generated` with
  action **`token_generated`** (`moduleEventBuilderFactory`, data `{ id }` for one invite),
  `invite.created`. The answer is `refetchInvite` (`query.graph` with the retrieve config): the
  token is in it (redacted only with RBAC installed).
- `POST /admin/invites/:id/resend`: new token and `expires_at`; `user.invite.updated`,
  `user.user.invite.token_generated` with action **`created`** (sic), `invite.resent`. A missing
  invite: `400 The following invites do not exist: <id>`.
- `DELETE /admin/invites/:id`: soft delete, `user.invite.deleted`, `invite.deleted`.
- `POST /admin/invites/accept?token=`: `AUTHENTICATE = false` plus its own
  `authenticate("user", ["session", "bearer"], { allowUnregistered: true })`; a token with an
  actor is a 400. `validateInviteToken` (signature, expiry, the live invite of `payload.id`, the
  **same token as stored**: a resend rotates it, so the old token is refused, checked; not
  expired), `createUsersWorkflow` (`user.user.created`, `user.created`), then in parallel
  `setAuthAppMetadataStep` (`user_id`), the invite soft deleted (`user.invite.deleted`; `accepted`
  stays **false**) and `invite.accepted`. Any error: `401 {"message":"Unauthorized"}`. The answer
  is the workflow's result, `{ user }` with every column (no `fields`).

## What rustdusa answers

For a plain admin bearer token (`admin_customers::admin_actor`: no cookie, no RBAC module),
Medusa's bus configured, and only `fields` in the query (relations within the customer module,
one level: a customer's `addresses` and `groups`, a group's `customers`; none for users and
invites). The deletions take no query and no body.

- Customers: the create with strings and a metadata object (no `null`, no `additional_data`) when
  no live guest has the email; the update (text and email `null` allowed, metadata a non-empty
  object), the no-op update included (only `customer.updated`), and the 404; the deletion of a
  live guest (with its addresses).
- Addresses: create, update (the no-op too) and delete of a live address of the customer of the
  path; the customer live and without soft-deleted addresses.
- Memberships: one id to add (pair not linked yet) or to remove (linked at most once), customer
  and group live.
- Groups: create (name free), update (and its 404; metadata a non-empty object), delete of a live
  group.
- Users: the update of a live user, the self-deletion 400, the deletion of a live user without
  rows in `user_rbac_role`, `user_preference`, `view_configuration`, `layout_configuration` and
  whose identity (if any) has no other actor.
- Invites: list and retrieve (the generic reader), create (no roles; email free of users and live
  invites), resend and delete of a live invite, accept with a live invite whose stored token is
  the one sent and not expired, an email no live user has, an identity without `user_id`, and
  string fields.

## Left to Medusa

Every error answer of the workflows except the two 404s and the self-deletion 400 (a taken
email or name, a missing customer, group, address, user or invite, an invalid or rotated token),
`null` in a creation body, `{}`/`null` metadata on updates, `additional_data`, unknown keys,
batches of more than one id or adding and removing at once, deleting a customer with an account,
roles, `fields` on the accept, sessions, secret API keys. Assumed, like the other admin routes: no
RBAC module, the user module's default options, no hook handlers.

## Recorded cases versus scenario

Ids created during a recording differ between its two runs, so no later input can name them:
the inputs write on the fixture's guests (`shopper@`, `buyer@`) and admin user, and everything
chained on created rows (address updates and deletions, memberships, group updates and
deletions, invite tokens, accepting, deleting a user) is in `scenarios/admin-customers.json`.
