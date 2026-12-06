# Request validation (batch 7, slot 2)

What Medusa 2.23.1 answers when an admin write's body or query fails its zod schema, and how
`rust/app/src/validation.rs` answers the same.

## Medusa

- Route middlewares (`dist/api/admin/<route>/middlewares.js`), for every write ported here, run in
  this order: `authorize` (RBAC, a no-op without the module), `validateAndTransformBody(schema)`,
  (products only: `authorizeNestedProductWrites`, RBAC again), `validateAndTransformQuery(query,
  config)`. `authenticate` runs before all of them, so a missing or bad token is a 401 first.
- `validateAndTransformBody` (`framework/dist/http/utils/validate-body.js`): a schema factory is
  called with `req.additionalDataValidator` (none in a plain store: `WithAdditionalData` adds
  `additional_data: z.record(z.string(), z.unknown()).nullish()`), then `zodValidator`.
- `zodValidator` (`framework/dist/zod/zod-helpers.js`): `schema.strict()` on the top object,
  `parseAsync`, and on a `ZodError` `MedusaError(INVALID_DATA, "Invalid request: " +
  formatError(err, body))`. Any other error (a preprocess that throws) is rethrown: a 500.
- `formatError`: the first three issues, joined by `; `:
  - `invalid_type`: `Expected type: '<expected>' for field '<path>', got: '<value>'` when the
    value is in the body, else `Field '<path>' is required`;
  - `invalid_value` (enum, literal): `Expected: '<values, joined>' for field '<path>', but got:
    '<value>'`, or `required` when the value is not in the body;
  - `invalid_union`: `formatUnionError`, over every option's issues (paths prefixed): the
    expected types of the wrong-typed values that are in the body, joined, with the first
    wrong-typed issue's path and value; else the first missing one as `required`; else
    `Invalid input`;
  - `too_small` / `too_big`: `Value for field '<path>' too small, expected at least: '<n>'` (the
    same text for `gt` and `gte`);
  - `unrecognized_keys`: `Unrecognized fields: '<keys>'` (no path, nested strict objects too);
  - anything else (`custom`, `invalid_format`): the issue's message (`Invalid email address`).
- Paths are joined with `, `. The value is looked up with `getValueFromBody`, which walks only
  `isObject` values (`constructor.name === "Object"`): never into an array. So every issue
  under an array element finds `undefined`, and a wrong type or enum value there is reported as
  `Field 'create, 0, operator' is required` (recorded).
- Values print as template literals: arrays joined by `,` (`null` elements empty), objects as
  `[object Object]`.
- zod v4.6.7 semantics (`zod/v4/core/schemas.cjs`): an object parses its shape in order, then
  its unknown keys (`continue: true`: never aborting), then its checks; checks (`min`, `gt`,
  `email`, refinements) run only while no aborting issue (`continue !== true`: wrong type, enum
  value, union, `.int()` on a fraction) is in the node's payload. A union returns its first
  option without issues, else the issues of its only non-aborted option, else `invalid_union`.
  `z.any()` on a missing key is a `nonoptional` invalid type (`required`).
- Query: `normalizeQuery` (dotted keys nest, single-element arrays split on commas), then the
  same `zodValidator`. Write routes take `createSelectParams()` (`fields`) except the promotion
  rule batches (`promotion_type`, `application_method_type`, `application_method_target_type`:
  `?fields=` is an unknown key there) and the image batches (no query validator).
- Body parser: `express.json()` with its `100kb` limit (batch routes `2mb`); no body is `{}`.

## The port

- `tools/zod_schemas.js` walks the zod v4 defs of the routes' own schemas and writes
  `rust/app/src/validation/schemas.rs` (69 schemas). Unmodeled nodes are `Kind::Opaque` /
  `Check::Opaque`: pipes (`booleanString`, transforms), dates, discriminated unions, the campaign
  budget refinements. `z.preprocess((val) => val.trim(), ...)` (stock location names) is
  `Kind::Trimmed`: a string trimmed, anything else (a missing key too) throws in Medusa, so it is
  declined. Refinements are recognized by their source (`refines::*`): shipping option
  `type`/`type_id`, `promoRefinement`, automatic promotions without a limit, and the products'
  removed `options` (`Check::Removed`).
- It also writes `validation/vectors.json`: 5403 bodies around a valid sample of each schema
  (every field set to 13 probe values, fields of array elements, unknown keys), each with what
  Medusa's `zodValidator` answers. The unit test checks the port answers each one the same or
  declines it (5187 answered, no difference).
- `validation::layer` is a router layer: for a request whose Medusa endpoint (picked from
  `medusa-routes.json` as Express routes it: literal segments over parameters, case-insensitive,
  exact case required here) is one of `ROUTES`, an admin bearer (`admin_actor`: ported routes, no
  RBAC), no cookie, a declared body length within 100kb, a JSON object body: the 400 when the body
  or then the query is refused. Everything else goes on to the route untouched (the body is put
  back), so the routes' own answers and forwards are unchanged.
- Declined (Medusa answers): an opaque field present, a refinement it does not run, a number
  JavaScript would print in another form (exponents, beyond 2^53, `-0`), a body with a key
  `Object.prototype` has (`constructor`, `__proto__`...), a query with escapes, `+`, brackets,
  dots or a repeated key.
- `auth_mfa::zod` (the flat mini-zod) is left as is; `mfa_schemas_alike` checks the general
  validator gives its answers on its kinds.
