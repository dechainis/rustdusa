use super::*;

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
        "INVITE_CREATE" => &INVITE_CREATE,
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
        "TYPE_CREATE" => &TYPE_CREATE,
        "TYPE_UPDATE" => &TYPE_UPDATE,
        "COLLECTION_CREATE" => &COLLECTION_CREATE,
        "COLLECTION_UPDATE" => &COLLECTION_UPDATE,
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
        "DRAFT_UPDATE" => &DRAFT_UPDATE,
        "DRAFT_ITEMS_ADD" => &DRAFT_ITEMS_ADD,
        "DRAFT_ITEM_UPDATE" => &DRAFT_ITEM_UPDATE,
        "DRAFT_ACTION_ITEM" => &DRAFT_ACTION_ITEM,
        "DRAFT_PROMOTIONS_ADD" => &DRAFT_PROMOTIONS_ADD,
        "DRAFT_PROMOTIONS_REMOVE" => &DRAFT_PROMOTIONS_REMOVE,
        "DRAFT_SHIPPING_ADD" => &DRAFT_SHIPPING_ADD,
        "DRAFT_ACTION_SHIPPING" => &DRAFT_ACTION_SHIPPING,
        "DRAFT_SHIPPING_UPDATE" => &DRAFT_SHIPPING_UPDATE,
        "ORDER_UPDATE" => &ORDER_UPDATE,
        "ORDER_COMPLETE" => &ORDER_COMPLETE,
        "MFA_CHALLENGE_VERIFY" => &MFA_CHALLENGE_VERIFY,
        "MFA_FACTOR_CREATE" => &MFA_FACTOR_CREATE,
        "MFA_FACTOR_VERIFY" => &MFA_FACTOR_VERIFY,
        "MFA_FACTOR_DISABLE" => &MFA_FACTOR_DISABLE,
        "MFA_RECOVERY_CODES" => &MFA_RECOVERY_CODES,
        "UPLOAD_PRESIGNED" => &UPLOAD_PRESIGNED,
        "PRODUCT_IMPORT" => &PRODUCT_IMPORT,
        "CUSTOMER_EXPORT" => &CUSTOMER_EXPORT,
        "STORE_RETURN_CREATE" => &STORE_RETURN_CREATE,
        "STORE_CUSTOMER_CREATE" => &STORE_CUSTOMER_CREATE,
        "STORE_CUSTOMER_UPDATE" => &STORE_CUSTOMER_UPDATE,
        "STORE_SEARCH_BATCH" => &STORE_SEARCH_BATCH,
        "STORE_SEARCH_QUERY" => &STORE_SEARCH_QUERY,
        "LAYOUT_SET" => &LAYOUT_SET,
        "TRANSLATIONS_BATCH" => &TRANSLATIONS_BATCH,
        "TRANSLATION_SETTINGS_BATCH" => &TRANSLATION_SETTINGS_BATCH,
        "SEARCH_REINDEX" => &SEARCH_REINDEX,
        "WORKFLOW_RUN" => &WORKFLOW_RUN,
        "WORKFLOW_STEP" => &WORKFLOW_STEP,
        "Q_CUSTOMER" => &Q_CUSTOMER,
        "Q_USER" => &Q_USER,
        "Q_INVITE" => &Q_INVITE,
        "Q_PRODUCT" => &Q_PRODUCT,
        "Q_VARIANT" => &Q_VARIANT,
        "Q_TAG" => &Q_TAG,
        "Q_TYPE" => &Q_TYPE,
        "Q_COLLECTION" => &Q_COLLECTION,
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
        "CUSTOMER_GROUP_CREATE" => &CUSTOMER_GROUP_CREATE,
        "CUSTOMER_GROUP_UPDATE" => &CUSTOMER_GROUP_UPDATE,
        "REFUND_REASON_CREATE" => &REFUND_REASON_CREATE,
        "REFUND_REASON_UPDATE" => &REFUND_REASON_UPDATE,
        "RESERVATION_CREATE" => &RESERVATION_CREATE,
        "RESERVATION_UPDATE" => &RESERVATION_UPDATE,
        "TAX_REGION_CREATE" => &TAX_REGION_CREATE,
        "TAX_REGION_UPDATE" => &TAX_REGION_UPDATE,
        "SHIPPING_PROFILE_CREATE" => &SHIPPING_PROFILE_CREATE,
        "SHIPPING_PROFILE_UPDATE" => &SHIPPING_PROFILE_UPDATE,
        "Q_CUSTOMER_GROUP" => &Q_CUSTOMER_GROUP,
        "Q_REFUND_REASONS" => &Q_REFUND_REASONS,
        "Q_REFUND_REASON" => &Q_REFUND_REASON,
        "Q_RESERVATION" => &Q_RESERVATION,
        "Q_TAX_REGIONS" => &Q_TAX_REGIONS,
        "Q_SHIPPING_PROFILES" => &Q_SHIPPING_PROFILES,
        "Q_SHIPPING_PROFILE" => &Q_SHIPPING_PROFILE,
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
        "CAMPAIGN_CREATE" => &CAMPAIGN_CREATE,
        "CAMPAIGN_UPDATE" => &CAMPAIGN_UPDATE,
        "PRICE_LIST_CREATE" => &PRICE_LIST_CREATE,
        "PRICE_LIST_UPDATE" => &PRICE_LIST_UPDATE,
        "PRICE_LIST_PRODUCTS" => &PRICE_LIST_PRODUCTS,
        "PRICE_LIST_PRICES_BATCH" => &PRICE_LIST_PRICES_BATCH,
        "ORDER_TRANSFER" => &ORDER_TRANSFER,
        "ORDER_TRANSFER_GUEST" => &ORDER_TRANSFER_GUEST,
        "ORDER_FULFILLMENT" => &ORDER_FULFILLMENT,
        "Q_CAMPAIGN" => &Q_CAMPAIGN,
        "Q_PRICE_LISTS" => &Q_PRICE_LISTS,
        "Q_PRICE_LIST" => &Q_PRICE_LIST,
        "Q_PRICE_LIST_PRICE" => &Q_PRICE_LIST_PRICE,
        "Q_ORDER" => &Q_ORDER,
        "Q_PROMOTION_RULE_TYPE" => &Q_PROMOTION_RULE_TYPE,
        "VERIFICATION_REQUEST" => &VERIFICATION_REQUEST,
        "VERIFICATION_CONFIRM" => &VERIFICATION_CONFIRM,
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

/// The messages the route modules' own validators (`drafts::zod`, `auth_mfa::zod`, folded in
/// here in batch 8) were checked against, on the generated schemas the routes now use.
#[test]
fn route_schemas_as_recorded() {
    use schemas::*;
    let run = |body: Value, schema: &'static Object| answer(check(&object(body), schema));
    let invalid = |m: &str| Some(Some(format!("Invalid request: {m}")));
    assert_eq!(
        run(json!({"status": "pending"}), &DRAFT_UPDATE),
        invalid("Unrecognized fields: 'status'")
    );
    assert_eq!(
        run(json!({"items": [{"quantity": 1}]}), &DRAFT_ITEMS_ADD),
        invalid("Items must have either a variant_id or a title")
    );
    assert_eq!(
        run(json!({"unit_price": 2}), &DRAFT_ACTION_ITEM),
        invalid("Field 'quantity' is required")
    );
    assert_eq!(
        run(json!({"quantity": 1, "internal_note": null}), &DRAFT_ITEM_UPDATE),
        invalid("Expected type: 'string' for field 'internal_note', got: 'null'")
    );
    assert_eq!(
        run(json!({}), &DRAFT_PROMOTIONS_ADD),
        invalid("Field 'promo_codes' is required")
    );
    assert_eq!(
        run(json!({"custom_amount": 2}), &DRAFT_SHIPPING_ADD),
        invalid("Field 'shipping_option_id' is required")
    );
    assert_eq!(
        run(json!({"note": "x"}), &ORDER_UPDATE),
        invalid("Unrecognized fields: 'note'")
    );
    assert_eq!(
        run(json!({"shipping_address": {"city": "Lima"}}), &DRAFT_UPDATE),
        Some(None)
    );
    assert_eq!(
        run(
            json!({"items": [{"title": "a"}, {"title": 1, "quantity": 1}], "x": 1}),
            &DRAFT_ITEMS_ADD
        ),
        invalid(
            "Field 'items, 0, quantity' is required; Field 'items, 1, title' is required; \
             Unrecognized fields: 'x'"
        )
    );
    assert_eq!(
        run(
            json!({"shipping_address": {"city": 2, "zip": "1"}, "email": 1}),
            &ORDER_UPDATE
        ),
        invalid(
            "Expected type: 'string' for field 'email', got: '1'; Expected type: 'string' for \
             field 'shipping_address, city', got: '2'; Unrecognized fields: 'zip'"
        )
    );
    assert_eq!(
        run(json!({"metadata": 1}), &ORDER_UPDATE),
        invalid("Expected type: 'record' for field 'metadata', got: '1'")
    );
    assert_eq!(
        run(json!({"promo_codes": [1]}), &DRAFT_PROMOTIONS_REMOVE),
        invalid("Field 'promo_codes, 0' is required")
    );
    assert_eq!(run(json!({}), &MFA_RECOVERY_CODES), Some(None));
    for (count, message) in [
        (json!(0), "Value for field 'count' too small, expected at least: '1'"),
        (json!(51), "Value for field 'count' too big, expected at most: '50'"),
        (json!(1.5), "Expected type: 'int' for field 'count', got: '1.5'"),
        (json!(0.5), "Expected type: 'int' for field 'count', got: '0.5'"),
        (json!("x"), "Expected type: 'number' for field 'count', got: 'x'"),
    ] {
        assert_eq!(
            run(json!({ "count": count }), &MFA_RECOVERY_CODES),
            invalid(message)
        );
    }
    assert_eq!(
        run(json!({"x": 1}), &MFA_FACTOR_VERIFY),
        invalid("Field 'code' is required; Unrecognized fields: 'x'")
    );
    assert_eq!(
        run(json!({"code": ""}), &MFA_FACTOR_VERIFY),
        invalid("Value for field 'code' too small, expected at least: '1'")
    );
    assert_eq!(
        run(json!({"code": 123}), &MFA_FACTOR_VERIFY),
        invalid("Expected type: 'string' for field 'code', got: '123'")
    );
    assert_eq!(
        run(json!({"format": "xml"}), &CUSTOMER_EXPORT),
        invalid("Expected: 'csv, json' for field 'format', but got: 'xml'")
    );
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
