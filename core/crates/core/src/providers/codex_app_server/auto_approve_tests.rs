//! Schema-derived 0.178.0 shapes, not captured live frames or positive qualification.
use super::*;

fn fixture(kind: Kind) -> Value {
    let source = if kind == Kind::File {
        include_str!("fixtures/auto_approve/patch.json")
    } else {
        include_str!("fixtures/auto_approve/command.json")
    };
    let mut frame: Value = serde_json::from_str(source).unwrap();
    if kind == Kind::Command {
        frame["params"]["cwd"] = json!(std::env::temp_dir());
    }
    frame["params"].clone()
}

fn patch() -> Value {
    json!([{"path":"notes.txt","kind":"add","diff":"synthetic\n"}])
}

fn request(kind: Kind, native: Value, patch: Option<&Value>) -> approval::Request {
    let key = approval::Key {
        instance: 1,
        generation: 1,
        turn: 1,
        request: "request-synthetic".into(),
        item: Some(native["itemId"].as_str().unwrap().into()),
        owner: None,
        ticket: None,
    };
    let preview = kind.preview(&native, patch, true);
    let evidence = Some(approval::Evidence::decode("codex", &key, native, &preview));
    approval::Request {
        key,
        preview,
        evidence,
        credit: None,
    }
}

fn assert_refusal(mut request: approval::Request) {
    assert_eq!(
        approval::policy_decision("auto_approve", &request),
        Some("decline")
    );
    let live = approval::Live::with_policy(&request, Some("auto_approve".into()));
    let positive = approval::Reply {
        key: request.key.clone(),
        decision: "accept".into(),
        fields: Default::default(),
        credit: None,
    };
    assert!(
        !live.accepts(&positive),
        "native writer must refuse an unqualified grant"
    );
    request.restrict_policy("auto_approve");
    assert_eq!(request.preview["decisions"], json!(["decline", "cancel"]));
}

#[test]
fn schema_patch_absence_null_and_claimed_locality_never_qualify() {
    let native = fixture(Kind::File);
    assert!(native.get("environmentId").is_none());
    assert_eq!(native.get("grantRoot"), Some(&Value::Null));
    for environment in [
        None,
        Some(Value::Null),
        Some(json!("local")),
        Some(json!("remote")),
    ] {
        let mut native = native.clone();
        if let Some(environment) = environment {
            native["environmentId"] = environment;
        }
        // Even a claimed local field supplies no continuous active-turn proof.
        assert_refusal(request(Kind::File, native, Some(&patch())));
    }
}

#[test]
fn schema_command_and_each_authority_mutation_remain_refused() {
    let native = fixture(Kind::Command);
    // Complete manual previews are not automatic scope attestations.
    assert_eq!(
        Kind::Command.preview(&native, None, true)["preview_complete"],
        true
    );
    assert_refusal(request(Kind::Command, native.clone(), None));
    for (field, value) in [
        ("environmentId", Value::Null),
        ("environmentId", json!("remote")),
        ("additionalPermissions", json!({"network":{}})),
        (
            "networkApprovalContext",
            json!({"host":"example.invalid","protocol":"https"}),
        ),
        ("proposedExecpolicyAmendment", json!(["echo"])),
        (
            "proposedNetworkPolicyAmendments",
            json!([{"host":"example.invalid","action":"allow"}]),
        ),
        (
            "availableDecisions",
            json!(["accept","decline","cancel",{"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["echo"]}}]),
        ),
        ("unknownScope", json!(true)),
    ] {
        let mut mutated = native.clone();
        mutated[field] = value;
        assert_refusal(request(Kind::Command, mutated, None));
    }
    let mut absent = native;
    absent.as_object_mut().unwrap().remove("environmentId");
    assert_refusal(request(Kind::Command, absent, None));
}

#[test]
fn patch_root_changes_and_rename_destinations_do_not_supply_locality() {
    for root in [None, Some(Value::Null), Some(json!(std::env::temp_dir()))] {
        let mut native = fixture(Kind::File);
        native.as_object_mut().unwrap().remove("grantRoot");
        if let Some(root) = root {
            native["grantRoot"] = root;
        }
        for changes in [
            None,
            Some(Value::Null),
            Some(patch()),
            Some(json!([
                {"path":"notes.txt","kind":"move","move_path":"../outside.txt","diff":"synthetic"}
            ])),
        ] {
            assert_refusal(request(Kind::File, native.clone(), changes.as_ref()));
        }
    }
}

#[test]
fn patch_cache_replacement_completion_and_foreign_envelopes_retire_preview() {
    let params = json!({"threadId":"t","turnId":"u","item":{
        "id":"i","type":"fileChange","status":"inProgress",
        "changes":[{"path":"notes.txt","kind":{"type":"add"},"diff":"synthetic"}]
    }});
    let mut cache = Patches::default();
    let (id, changes) = patch_frame("item/started", &params).unwrap();
    cache.update(id.as_str().unwrap(), "item/started", changes);
    assert!(cache.get("i").is_some());
    assert!(cache.get("other-item").is_none());
    for envelope in ["", "/item"] {
        for (field, value, kept) in [
            ("environmentId", json!("remote"), false),
            ("environmentId", json!("local"), true),
            ("startedAtMs", json!("now"), false),
            ("unknownScope", json!("remote"), true),
        ] {
            let mut changed = params.clone();
            changed.pointer_mut(envelope).unwrap()[field] = value;
            let (_, changes) = patch_frame("item/started", &changed).unwrap();
            assert_eq!(changes.is_some(), kept, "{envelope} {field}");
        }
    }
    cache.update("i", "item/fileChange/patchUpdated", Some(&json!([
        {"path":"notes.txt","kind":{"type":"update","move_path":"../outside.txt"},"diff":"replacement"}
    ])));
    assert_eq!(cache.get("i").unwrap()[0]["move_path"], "../outside.txt");
    cache.update("i", "item/completed", None);
    assert!(cache.get("i").is_none());
    cache.update(
        "i",
        "item/fileChange/patchUpdated",
        Some(&params["item"]["changes"]),
    );
    assert!(
        cache.get("i").is_none(),
        "a late update cannot recreate a retired item"
    );
}

#[test]
fn patch_decoder_ignores_unknown_change_fields_but_no_unknown_kind_field() {
    let native =
        json!([{"path":"notes.txt","kind":{"type":"update","move_path":null},"diff":"synthetic"}]);
    let shown = changes(&native).unwrap();
    let mut entry = native.clone();
    entry[0]["unknownScope"] = json!(true);
    assert_eq!(changes(&entry).unwrap(), shown);
    // The manual preview is complete, the automatic grant still refuses.
    assert_refusal(request(
        Kind::File,
        fixture(Kind::File),
        Some(&Value::Array(shown)),
    ));
    let mut kind = native;
    kind[0]["kind"]["unknownScope"] = json!(true);
    assert!(changes(&kind).is_none());
}

#[test]
fn change_locations_must_name_the_displayed_paths_for_an_approval_only() {
    let update = |uri: Value, move_path: Value, move_uri: Value| {
        json!([{"path":"/work/a b","pathUri":uri,"diff":"synthetic",
            "kind":{"type":"update","move_path":move_path,"movePathUri":move_uri}}])
    };
    let source = json!("env://local/work/a%20b");
    let target = json!("/work/c");
    for (native, approvable) in [
        (update(Value::Null, Value::Null, Value::Null), true),
        (update(source.clone(), Value::Null, Value::Null), true),
        (update(source.clone(), target.clone(), Value::Null), true),
        (update(source.clone(), target.clone(), json!("env://local/work/c")), true),
        (update(json!("env://build/work/a%20b"), Value::Null, Value::Null), false),
        (update(json!("env://local/work/other"), Value::Null, Value::Null), false),
        (update(json!(true), Value::Null, Value::Null), false),
        (update(source.clone(), target.clone(), json!("env://build/work/c")), false),
        (update(source.clone(), target, json!("env://local/work/d")), false),
        (update(source, Value::Null, json!("env://local/work/c")), false),
    ] {
        assert!(changes(&native).is_some(), "{native}");
        assert_eq!(approvable_changes(&native).is_some(), approvable, "{native}");
    }
    for (environment, approvable) in [("build", false), ("local", true)] {
        let native = json!([{"path":"/work/a","kind":{"type":"add"},"diff":"",
            "environmentId":environment}]);
        assert_eq!(approvable_changes(&native).is_some(), approvable, "{environment}");
    }
    let mut add = json!([{"path":"/work/a","kind":{"type":"add","movePathUri":null},"diff":""}]);
    assert!(changes(&add).is_none(), "only an update can move");
    add[0]["kind"] = json!({"type":"add"});
    assert!(approvable_changes(&add).is_some());
    // Streamed previews name a file relative to the working directory.
    let streamed = json!([{"path":"a","pathUri":"env://local/work/a","kind":{"type":"add"},"diff":""}]);
    assert!(changes(&streamed).is_some());
    assert!(approvable_changes(&streamed).is_none());
}
