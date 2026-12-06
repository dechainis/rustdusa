use super::*;
use crate::auth_mfa::zod;

fn answer(outcome: Outcome) -> Option<Option<String>> {
    match outcome {
        Outcome::Valid => Some(None),
        Outcome::Unknown => None,
        Outcome::Invalid(r) => {
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
            let bytes = futures_util::FutureExt::now_or_never(axum::body::to_bytes(
                r.into_body(),
                usize::MAX,
            ))
            .unwrap()
            .unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["type"], "invalid_data");
            Some(Some(v["message"].as_str().unwrap().to_owned()))
        }
    }
}

fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!("not an object"),
    }
}

fn schema(name: &str) -> &'static Object {
    use schemas::*;
    match name {
        "CUSTOMER_CREATE" => &CUSTOMER_CREATE,
        "CUSTOMER_UPDATE" => &CUSTOMER_UPDATE,
        "CUSTOMER_ADDRESS" => &CUSTOMER_ADDRESS,
        "LINK" => &LINK,
        "USER_UPDATE" => &USER_UPDATE,
        "PRODUCT_CREATE" => &PRODUCT_CREATE,
        "PRODUCT_UPDATE" => &PRODUCT_UPDATE,
        "PRODUCTS_BATCH" => &PRODUCTS_BATCH,
        "VARIANT_CREATE" => &VARIANT_CREATE,
        "VARIANT_UPDATE" => &VARIANT_UPDATE,
        "VARIANTS_BATCH" => &VARIANTS_BATCH,
        "PRODUCT_OPTIONS_LINK" => &PRODUCT_OPTIONS_LINK,
        "VARIANT_ITEMS_BATCH" => &VARIANT_ITEMS_BATCH,
        "VARIANT_ITEM_CREATE" => &VARIANT_ITEM_CREATE,
        "VARIANT_ITEM_UPDATE" => &VARIANT_ITEM_UPDATE,
        "IMAGE_VARIANTS_BATCH" => &IMAGE_VARIANTS_BATCH,
        "VARIANT_IMAGES_BATCH" => &VARIANT_IMAGES_BATCH,
        "TAG_CREATE" => &TAG_CREATE,
        "TAG_UPDATE" => &TAG_UPDATE,
        "CATEGORY_CREATE" => &CATEGORY_CREATE,
        "CATEGORY_UPDATE" => &CATEGORY_UPDATE,
        "OPTION_CREATE" => &OPTION_CREATE,
        "OPTION_UPDATE" => &OPTION_UPDATE,
        "OPTION_VALUE_UPDATE" => &OPTION_VALUE_UPDATE,
        "ITEM_CREATE" => &ITEM_CREATE,
        "ITEM_UPDATE" => &ITEM_UPDATE,
        "LEVELS_BATCH" => &LEVELS_BATCH,
        "LEVEL_CREATE" => &LEVEL_CREATE,
        "ITEM_LEVELS_BATCH" => &ITEM_LEVELS_BATCH,
        "LEVEL_UPDATE" => &LEVEL_UPDATE,
        "LOCATION_CREATE" => &LOCATION_CREATE,
        "LOCATION_UPDATE" => &LOCATION_UPDATE,
        "LOCATION_FULFILLMENT_SET" => &LOCATION_FULFILLMENT_SET,
        "REGION_CREATE" => &REGION_CREATE,
        "REGION_UPDATE" => &REGION_UPDATE,
        "TAX_RATE_CREATE" => &TAX_RATE_CREATE,
        "TAX_RATE_UPDATE" => &TAX_RATE_UPDATE,
        "TAX_RATE_RULE" => &TAX_RATE_RULE,
        "RETURN_REASON_CREATE" => &RETURN_REASON_CREATE,
        "RETURN_REASON_UPDATE" => &RETURN_REASON_UPDATE,
        "SHIPPING_OPTION_CREATE" => &SHIPPING_OPTION_CREATE,
        "SHIPPING_OPTION_UPDATE" => &SHIPPING_OPTION_UPDATE,
        "SHIPPING_OPTION_RULES_BATCH" => &SHIPPING_OPTION_RULES_BATCH,
        "PROMOTION_CREATE" => &PROMOTION_CREATE,
        "PROMOTION_UPDATE" => &PROMOTION_UPDATE,
        "PROMOTION_RULES_BATCH" => &PROMOTION_RULES_BATCH,
        "SERVICE_ZONE_CREATE" => &SERVICE_ZONE_CREATE,
        "SERVICE_ZONE_UPDATE" => &SERVICE_ZONE_UPDATE,
        "PAYMENT_CAPTURE" => &PAYMENT_CAPTURE,
        "Q_CUSTOMER" => &Q_CUSTOMER,
        "Q_USER" => &Q_USER,
        "Q_PRODUCT" => &Q_PRODUCT,
        "Q_VARIANT" => &Q_VARIANT,
        "Q_TAG" => &Q_TAG,
        "Q_CATEGORY" => &Q_CATEGORY,
        "Q_OPTION" => &Q_OPTION,
        "Q_OPTION_VALUE" => &Q_OPTION_VALUE,
        "Q_ITEM" => &Q_ITEM,
        "Q_LEVEL" => &Q_LEVEL,
        "Q_LOCATION" => &Q_LOCATION,
        "Q_REGION" => &Q_REGION,
        "Q_TAX_RATE" => &Q_TAX_RATE,
        "Q_RETURN_REASON" => &Q_RETURN_REASON,
        "Q_SHIPPING_OPTION" => &Q_SHIPPING_OPTION,
        "Q_SHIPPING_OPTION_RULE" => &Q_SHIPPING_OPTION_RULE,
        "Q_PROMOTION" => &Q_PROMOTION,
        "Q_PROMOTION_RULE" => &Q_PROMOTION_RULE,
        "Q_FULFILLMENT_SET" => &Q_FULFILLMENT_SET,
        "Q_PAYMENT" => &Q_PAYMENT,
        "CLAIM_CREATE" => &CLAIM_CREATE,
        "CLAIM_ITEMS" => &CLAIM_ITEMS,
        "CLAIM_ITEM_ACTION" => &CLAIM_ITEM_ACTION,
        "CLAIM_INBOUND_ITEMS" => &CLAIM_INBOUND_ITEMS,
        "CLAIM_SHIPPING" => &CLAIM_SHIPPING,
        "CLAIM_SHIPPING_ACTION" => &CLAIM_SHIPPING_ACTION,
        "CLAIM_OUTBOUND_ITEMS" => &CLAIM_OUTBOUND_ITEMS,
        "CLAIM_CANCEL" => &CLAIM_CANCEL,
        "EXCHANGE_CREATE" => &EXCHANGE_CREATE,
        "EXCHANGE_INBOUND_ITEMS" => &EXCHANGE_INBOUND_ITEMS,
        "EXCHANGE_INBOUND_ITEM_ACTION" => &EXCHANGE_INBOUND_ITEM_ACTION,
        "EXCHANGE_SHIPPING" => &EXCHANGE_SHIPPING,
        "EXCHANGE_SHIPPING_ACTION" => &EXCHANGE_SHIPPING_ACTION,
        "EXCHANGE_OUTBOUND_ITEMS" => &EXCHANGE_OUTBOUND_ITEMS,
        "EXCHANGE_OUTBOUND_ITEM_ACTION" => &EXCHANGE_OUTBOUND_ITEM_ACTION,
        "EXCHANGE_CANCEL" => &EXCHANGE_CANCEL,
        "RETURN_CREATE" => &RETURN_CREATE,
        "RETURN_UPDATE" => &RETURN_UPDATE,
        "RETURN_REQUEST_ITEMS" => &RETURN_REQUEST_ITEMS,
        "RETURN_ITEM_ACTION" => &RETURN_ITEM_ACTION,
        "RETURN_SHIPPING" => &RETURN_SHIPPING,
        "RETURN_SHIPPING_ACTION" => &RETURN_SHIPPING_ACTION,
        "RETURN_CONFIRM" => &RETURN_CONFIRM,
        "RETURN_CANCEL" => &RETURN_CANCEL,
        "RETURN_RECEIVE" => &RETURN_RECEIVE,
        "RETURN_RECEIVE_ITEMS" => &RETURN_RECEIVE_ITEMS,
        "ORDER_EDIT_CREATE" => &ORDER_EDIT_CREATE,
        "ORDER_EDIT_ADD_ITEMS" => &ORDER_EDIT_ADD_ITEMS,
        "ORDER_EDIT_ITEM_ACTION" => &ORDER_EDIT_ITEM_ACTION,
        "ORDER_EDIT_ITEM_QUANTITY" => &ORDER_EDIT_ITEM_QUANTITY,
        "ORDER_EDIT_SHIPPING" => &ORDER_EDIT_SHIPPING,
        "ORDER_EDIT_SHIPPING_ACTION" => &ORDER_EDIT_SHIPPING_ACTION,
        "ORDER_EDIT_REQUEST" => &ORDER_EDIT_REQUEST,
        "Q_CLAIM" => &Q_CLAIM,
        "Q_EXCHANGE" => &Q_EXCHANGE,
        "Q_RETURN" => &Q_RETURN,
        _ => panic!("no schema {name}"),
    }
}

/// Every vector `tools/zod_schemas.js` recorded from Medusa's own `zodValidator` is answered
/// alike or declined; most are answered.
#[test]
fn medusa_vectors() {
    let vectors: Vec<(String, String, Option<String>)> =
        serde_json::from_str(include_str!("vectors.json")).unwrap();
    let (mut answered, mut mismatches) = (0, Vec::new());
    for (name, body, expected) in &vectors {
        let body: Value = serde_json::from_str(body).unwrap();
        if let Some(got) = answer(check(&object(body.clone()), schema(name))) {
            answered += 1;
            if &got != expected {
                mismatches.push(format!(
                    "{name} {body}\n  medusa: {expected:?}\n  port:   {got:?}"
                ));
            }
        }
    }
    eprintln!("{answered}/{} vectors answered", vectors.len());
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(
        answered * 10 >= vectors.len() * 8,
        "{answered}/{} answered",
        vectors.len()
    );
}

/// The recorded `formatError` quirks, on a schema of each kind.
#[test]
fn recorded_messages() {
    let m = |name: &str, body: Value| answer(check(&object(body), schema(name))).unwrap();
    assert_eq!(
        m("CUSTOMER_CREATE", json!({"email": "nope"})).unwrap(),
        "Invalid request: Invalid email address"
    );
    assert_eq!(
        m("LEVELS_BATCH", json!({"update": [{"inventory_item_id": "i", "location_id": "l", "incoming_quantity": -1}]})).unwrap(),
        "Invalid request: Value for field 'update, 0, incoming_quantity' too small, expected at least: '0'"
    );
    assert_eq!(
        m(
            "PROMOTION_RULES_BATCH",
            json!({"create": [{"attribute": "a", "operator": "like", "values": ["v"]}]})
        )
        .unwrap(),
        "Invalid request: Field 'create, 0, operator' is required"
    );
    assert_eq!(
        m("SHIPPING_OPTION_UPDATE", json!({"metadata": null})).unwrap(),
        "Invalid request: Expected type: 'record' for field 'metadata', got: 'null'"
    );
    assert_eq!(
        m("PAYMENT_CAPTURE", json!({"amount": 0})).unwrap(),
        "Invalid request: Value for field 'amount' too small, expected at least: '0'"
    );
    assert_eq!(m("PAYMENT_CAPTURE", json!({})), None);
    assert_eq!(
        m("LINK", json!({"add": "p"})).unwrap(),
        "Invalid request: Expected type: 'array' for field 'add', got: 'p'"
    );
    assert_eq!(
        answer(check_query(Some("fields=id"), &schemas::Q_PROMOTION_RULE))
            .unwrap()
            .unwrap(),
        "Invalid request: Unrecognized fields: 'fields'"
    );
    assert!(
        answer(check_query(Some("fields=id"), &schemas::Q_PAYMENT))
            .unwrap()
            .is_none()
    );
    assert!(answer(check_query(Some("a.b=1"), &schemas::Q_PAYMENT)).is_none());
    assert!(answer(check_query(Some("x=1&x=2"), &schemas::Q_PAYMENT)).is_none());
}

#[test]
fn emails_as_zod() {
    for ok in ["a@b.co", "a.b@c.de", "x'y@a-b.cd.ef", "a+b_c-d@e9.fg"] {
        assert!(email(ok), "{ok}");
    }
    for bad in [
        "nope",
        "a@b",
        "a@b.c",
        ".a@b.co",
        "a.@b.co",
        "a..b@c.de",
        "a'@b.co",
        "a@-b.co",
        "a@b..co",
        "a@b.c1",
        "a@@b.co",
        "@b.co",
        "a@b.co.",
        "é@b.co",
    ] {
        assert!(!email(bad), "{bad}");
    }
}

/// The flat schemas of `auth_mfa` give the same answers here.
#[test]
fn mfa_schemas_alike() {
    static FLAT: Object = Object {
        fields: &[
            ("code", Kind::Str(&[Check::MinLen(1)])),
            ("label", Kind::Optional(&Kind::Nullable(&Kind::Str(&[])))),
            (
                "count",
                Kind::Optional(&Kind::Num(&[
                    Check::SafeInt,
                    Check::Above(1.0, true, "1"),
                    Check::Below(50.0, true, "50"),
                ])),
            ),
            ("format", Kind::Optional(&Kind::Enum(&["csv", "json"]))),
            (
                "metadata",
                Kind::Optional(&Kind::Nullable(&Kind::Record(&Kind::Any))),
            ),
            (
                "size",
                Kind::Optional(&Kind::Union(&[Kind::Num(&[]), Kind::Str(&[])])),
            ),
            ("n", Kind::Optional(&Kind::Num(&[]))),
        ],
        extra: Extra::Strip,
        checks: &[],
    };
    const MINI: &[zod::Field] = &[
        zod::Field::required("code", zod::Kind::Str { min: 1 }),
        zod::Field::optional("label", zod::Kind::NullableStr),
        zod::Field::optional("count", zod::Kind::Int { min: 1, max: 50 }),
        zod::Field::optional("format", zod::Kind::Enum(&["csv", "json"])),
        zod::Field::optional("metadata", zod::Kind::NullableRecord),
        zod::Field::optional("size", zod::Kind::NumOrStr),
        zod::Field::optional("n", zod::Kind::Num),
    ];
    let probes = [
        json!(null),
        json!(1),
        json!(0),
        json!(51),
        json!(1.5),
        json!(0.5),
        json!(""),
        json!("x"),
        json!(true),
        json!({}),
        json!([1]),
    ];
    let mut bodies = vec![
        json!({}),
        json!({"x": 1}),
        json!({"code": "c", "x": 1, "y": 2}),
    ];
    for (name, _) in FLAT.fields {
        for p in &probes {
            bodies.push(json!({"code": "c", *name: p}));
            bodies.push(json!({*name: p, "zz": 1}));
        }
    }
    let mut compared = 0;
    for body in bodies {
        let body = object(body);
        let mini = match zod::check(&body, MINI) {
            zod::Outcome::Valid => Outcome::Valid,
            zod::Outcome::Invalid(r) => Outcome::Invalid(r),
            zod::Outcome::Unknown => continue,
        };
        compared += 1;
        assert_eq!(answer(mini), answer(check(&body, &FLAT)), "{body:?}");
    }
    assert!(compared > 100, "{compared}");
}

#[test]
fn endpoints_as_medusa_routes_them() {
    assert_eq!(
        endpoint("POST", "/admin/products/batch"),
        Some("POST /admin/products/batch")
    );
    assert_eq!(
        endpoint("POST", "/admin/products/export"),
        Some("POST /admin/products/export")
    );
    assert_eq!(
        endpoint("POST", "/admin/products/prod_1"),
        Some("POST /admin/products/:id")
    );
    assert_eq!(endpoint("POST", "/admin/products/BATCH"), None);
    assert_eq!(endpoint("POST", "/admin/products/"), None);
    assert_eq!(
        endpoint("POST", "/admin/users/me"),
        Some("POST /admin/users/me")
    );
    assert_eq!(
        endpoint("POST", "/admin/inventory-items/location-levels/batch"),
        Some("POST /admin/inventory-items/location-levels/batch")
    );
    assert_eq!(
        endpoint("POST", "/admin/inventory-items/i/location-levels/batch"),
        Some("POST /admin/inventory-items/:id/location-levels/batch")
    );
    for (name, _, _) in ROUTES {
        assert!(endpoints().iter().any(|(_, _, e)| e == name), "{name}");
    }
}
