use kv_linux::apps_linux::{parse_desktop_entry, score_desktop_app, split_exec_args};

#[test]
fn parses_desktop_entry_with_localized_names_and_strips_field_codes() {
    let sample = r#"
[Desktop Entry]
Type=Application
Name=Text Editor
Name[zh_CN]=文本编辑器
GenericName=Editor
Exec=/usr/bin/gedit %U
Terminal=false
"#;
    let rec = parse_desktop_entry("org.gnome.gedit", sample).expect("valid desktop entry");
    assert_eq!(rec.name, "Text Editor");
    assert_eq!(split_exec_args(&rec.exec_cmd), vec!["/usr/bin/gedit"]);
    assert!(score_desktop_app(&rec, "文本编辑器") >= 100);
    assert!(score_desktop_app(&rec, "gedit") >= 60);
    assert_eq!(score_desktop_app(&rec, "unrelated-xyz"), 0);
}

#[test]
fn ignores_hidden_or_nodisplay_desktop_entries() {
    let sample =
        "[Desktop Entry]\nType=Application\nName=Internal Helper\nExec=/bin/true\nNoDisplay=true\n";
    assert!(parse_desktop_entry("helper", sample).is_none());
}
