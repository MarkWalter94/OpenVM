//! `type_text` bounds, the clock-sync reply and the `clock_sync` VM setting.
use lightvm_proto::{
    Capability, TOOL_MAX_TYPE_TEXT_CHARS, ToolCall, ToolReply, ToolsConfig, validate_type_text,
};

#[test]
fn type_text_is_a_ui_action_with_bounded_text() {
    let call = ToolCall::TypeText {
        text: "secret".into(),
    };
    assert_eq!(call.capability(), Capability::UiAct);
    assert!(!call.host_only());
    assert!(!format!("{call:?}").contains("secret"));
    assert_eq!(ToolReply::Ok.validate_for(&call).ok(), Some(()));
    assert!(
        ToolReply::Clipboard { text: "x".into() }
            .validate_for(&call)
            .is_err()
    );
    let json = serde_json::to_value(&call).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"op": "type_text", "text": "secret"})
    );

    validate_type_text("Caff\u{e8} \u{1F600}\r\n\tok").unwrap();
    validate_type_text(&"\u{1F600}".repeat(TOOL_MAX_TYPE_TEXT_CHARS)).unwrap();
    for (text, names) in [
        (String::new(), "empty"),
        ("a".repeat(TOOL_MAX_TYPE_TEXT_CHARS + 1), "4096"),
        ("a\u{1b}".into(), "position 1"),
        ("a\u{85}".into(), "control"),
        ("\0".into(), "control"),
    ] {
        let e = validate_type_text(&text).unwrap_err();
        assert!(e.contains(names), "{e}");
    }
}

#[test]
fn clock_replies_carry_the_drift_and_a_valid_code() {
    let ok = ToolReply::Clock {
        drift_ms: -90_000,
        set: true,
        code: None,
    };
    ok.validate().unwrap();
    assert_eq!(
        serde_json::to_value(&ok).unwrap(),
        serde_json::json!({"result": "clock", "drift_ms": -90000, "set": true})
    );
    let denied: ToolReply = serde_json::from_value(serde_json::json!(
        {"result": "clock", "drift_ms": 5000, "set": false, "code": "clock_denied"}
    ))
    .unwrap();
    denied.validate().unwrap();
    for bad in [
        ToolReply::Clock {
            drift_ms: 1,
            set: true,
            code: Some("clock_denied".into()),
        },
        ToolReply::Clock {
            drift_ms: 1,
            set: false,
            code: Some("Not A Code".into()),
        },
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
    // Never the answer to an agent call.
    assert!(ok.validate_for(&ToolCall::ClipboardRead).is_err());
}

#[test]
fn clock_sync_is_on_by_default_and_only_off_is_stored() {
    assert!(ToolsConfig::default().clock_sync);
    let parsed: ToolsConfig = serde_json::from_str("{}").unwrap();
    assert!(parsed.clock_sync && parsed.is_default());
    assert!(
        !serde_json::to_string(&ToolsConfig::default())
            .unwrap()
            .contains("clock_sync")
    );
    let off = ToolsConfig {
        clock_sync: false,
        ..Default::default()
    };
    let json = serde_json::to_string(&off).unwrap();
    assert!(json.contains("\"clock_sync\":false"), "{json}");
    assert_eq!(serde_json::from_str::<ToolsConfig>(&json).unwrap(), off);
}
