//! SAP ABAP structural extraction (tokensave-cli#1355).
//!
//! First version, plain ABAP only: programs, classes and their
//! implementations, interfaces, function modules, `FORM` subroutines,
//! class attributes and `INCLUDE` statements, with `Extends` and `Calls`
//! references. ABAP is case-insensitive, so names are lower-cased and a
//! reference written in another case still resolves.

#![cfg(feature = "lang-abap")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;

use tempfile::TempDir;
use tokensave_core::extraction::{AbapExtractor, LanguageExtractor};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, ExtractionResult, Node, NodeKind, Visibility};

const BASE_CLASS: &str = "\
CLASS zcl_base DEFINITION PUBLIC.
  PUBLIC SECTION.
    METHODS run.
ENDCLASS.
CLASS zcl_base IMPLEMENTATION.
  METHOD run.
  ENDMETHOD.
ENDCLASS.
";

const DERIVED_CLASS: &str = "\
CLASS ZCL_Derived DEFINITION PUBLIC INHERITING FROM ZCL_BASE FINAL CREATE PUBLIC.
  PUBLIC SECTION.
    METHODS run REDEFINITION.
    METHODS greet IMPORTING iv_name TYPE string.
    CLASS-METHODS create RETURNING VALUE(ro_obj) TYPE REF TO zcl_derived.
  PRIVATE SECTION.
    DATA mv_count TYPE i.
ENDCLASS.
CLASS zcl_derived IMPLEMENTATION.
  METHOD run.
    super->run( ).
    zcl_logger=>log_message( iv_text = 'run' ).
  ENDMETHOD.
  METHOD greet.
    CALL FUNCTION 'Z_SEND_MAIL' EXPORTING iv_text = iv_name.
    CALL FUNCTION lv_dynamic.
  ENDMETHOD.
  METHOD create.
    CREATE OBJECT ro_obj.
  ENDMETHOD.
  METHOD zif_greeter~hello.
  ENDMETHOD.
ENDCLASS.
";

const LOGGER_CLASS: &str = "\
CLASS zcl_logger DEFINITION PUBLIC.
  PUBLIC SECTION.
    CLASS-METHODS log_message IMPORTING iv_text TYPE string.
ENDCLASS.
CLASS zcl_logger IMPLEMENTATION.
  METHOD log_message.
  ENDMETHOD.
ENDCLASS.
";

const INTERFACE: &str = "\
INTERFACE zif_greeter PUBLIC.
  METHODS hello.
ENDINTERFACE.
";

const PDF_CLASS: &str = "\
CLASS zcl_pdf DEFINITION PUBLIC.
  PUBLIC SECTION.
    CLASS-METHODS create RETURNING VALUE(ro_pdf) TYPE REF TO zcl_pdf.
    METHODS add_page.
ENDCLASS.
CLASS zcl_pdf IMPLEMENTATION.
  METHOD create.
    DATA(ls_page) = VALUE ty_page( content = '' ).
    CREATE OBJECT ro_pdf.
  ENDMETHOD.
  METHOD add_page.
  ENDMETHOD.
ENDCLASS.
";

const PDF_DEMO: &str = "\
CLASS zcl_pdf_demo DEFINITION PUBLIC.
  PUBLIC SECTION.
    METHODS run.
ENDCLASS.
CLASS zcl_pdf_demo IMPLEMENTATION.
  METHOD run.
    DATA(lo_pdf) = zcl_pdf=>create( ).
    lo_pdf->add_page( ).
    DATA(lv_text) = zcl_pdf=>description.
    zcl_other=>create( ).
  ENDMETHOD.
ENDCLASS.
";

const FUNCTION_MODULE: &str = "\
FUNCTION z_send_mail.
  DATA lv_text TYPE string.
  PERFORM log_it.
ENDFUNCTION.
";

const REPORT: &str = "\
REPORT zdemo.
INCLUDE zdemo_top.
DATA gv_total TYPE i.
FORM log_it.
  WRITE 'logged'.
  CALL FUNCTION 'Z_SEND_MAIL'.
ENDFORM.
START-OF-SELECTION.
  PERFORM log_it.
";

fn extract(path: &str, source: &str) -> ExtractionResult {
    let result = AbapExtractor.extract(path, source);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    result
}

fn find<'a>(result: &'a ExtractionResult, kind: NodeKind, name: &str) -> &'a Node {
    result
        .nodes
        .iter()
        .find(|n| n.kind == kind && n.name == name)
        .unwrap_or_else(|| {
            let names: Vec<_> = result
                .nodes
                .iter()
                .map(|n| format!("{:?} {}", n.kind, n.name))
                .collect();
            panic!("no {kind:?} named {name}: {names:?}")
        })
}

fn call_names(result: &ExtractionResult) -> Vec<&str> {
    result
        .unresolved_refs
        .iter()
        .filter(|r| r.reference_kind == EdgeKind::Calls)
        .map(|r| r.reference_name.as_str())
        .collect()
}

#[test]
fn abap_files_are_handled_by_extension() {
    assert!(AbapExtractor.extensions().contains(&"abap"));
    assert_eq!(AbapExtractor.language_name(), "ABAP");
}

#[test]
fn a_class_definition_and_implementation_are_extracted() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let class = find(&result, NodeKind::Class, "zcl_derived");
    assert_eq!(class.start_line, 0);
    assert!(class
        .signature
        .as_deref()
        .unwrap()
        .contains("INHERITING FROM"));
    find(&result, NodeKind::Impl, "zcl_derived");
    for method in ["run", "greet", "create"] {
        let node = find(&result, NodeKind::Method, method);
        assert_eq!(
            node.qualified_name,
            format!("src/zcl_derived.clas.abap::zcl_derived::{method}")
        );
    }
}

#[test]
fn the_superclass_is_an_extends_reference() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let class = find(&result, NodeKind::Class, "zcl_derived");
    assert!(result.unresolved_refs.iter().any(|r| {
        r.from_node_id == class.id
            && r.reference_kind == EdgeKind::Extends
            && r.reference_name == "zcl_base"
    }));
}

#[test]
fn class_attributes_are_fields_with_their_section_visibility() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let field = find(&result, NodeKind::Field, "mv_count");
    assert_eq!(field.visibility, Visibility::Private);
}

#[test]
fn method_declarations_in_a_class_are_not_duplicated() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let greets = result
        .nodes
        .iter()
        .filter(|n| n.name == "greet" && n.kind == NodeKind::Method)
        .count();
    assert_eq!(greets, 1, "only the implementation is a node");
}

#[test]
fn an_interface_method_implementation_is_named_after_the_method() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let hello = find(&result, NodeKind::Method, "hello");
    assert!(hello
        .signature
        .as_deref()
        .unwrap()
        .contains("zif_greeter~hello"));
}

#[test]
fn an_interface_and_its_methods_are_extracted() {
    let result = extract("src/zif_greeter.intf.abap", INTERFACE);
    find(&result, NodeKind::Interface, "zif_greeter");
    let hello = find(&result, NodeKind::Method, "hello");
    assert_eq!(
        hello.qualified_name,
        "src/zif_greeter.intf.abap::zif_greeter::hello"
    );
}

#[test]
fn method_and_function_calls_are_references() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let calls = call_names(&result);
    assert!(calls.contains(&"run"), "{calls:?}");
    assert!(calls.contains(&"zcl_logger::log_message"), "{calls:?}");
    assert!(calls.contains(&"z_send_mail"), "{calls:?}");
    assert!(
        !calls.contains(&"lv_dynamic"),
        "a dynamic CALL FUNCTION names a variable: {calls:?}"
    );
}

#[test]
fn a_function_module_is_a_function() {
    let result = extract("src/zfg_mail.fugr.z_send_mail.abap", FUNCTION_MODULE);
    let function = find(&result, NodeKind::Function, "z_send_mail");
    assert!(
        !result.nodes.iter().any(|n| n.name == "lv_text"),
        "local variables are not indexed"
    );
    let perform = result
        .unresolved_refs
        .iter()
        .find(|r| r.reference_name == "log_it")
        .expect("PERFORM reference");
    assert_eq!(perform.from_node_id, function.id);
}

#[test]
fn a_report_its_include_and_its_forms_are_extracted() {
    let result = extract("src/zdemo.prog.abap", REPORT);
    find(&result, NodeKind::Module, "zdemo");
    find(&result, NodeKind::Include, "zdemo_top");
    assert!(result
        .unresolved_refs
        .iter()
        .any(|r| { r.reference_kind == EdgeKind::Uses && r.reference_name == "zdemo_top" }));
    let form = find(&result, NodeKind::Function, "log_it");
    assert_eq!((form.start_line, form.end_line), (3, 6));
    let call = result
        .unresolved_refs
        .iter()
        .find(|r| r.reference_name == "z_send_mail")
        .expect("CALL FUNCTION inside the form");
    assert_eq!(call.from_node_id, form.id, "the form is the caller");
    let perform = result
        .unresolved_refs
        .iter()
        .find(|r| r.reference_name == "log_it")
        .expect("PERFORM after the form");
    assert_ne!(perform.from_node_id, form.id);
}

#[test]
fn unparsable_statements_do_not_stop_extraction() {
    let source = "\
CLASS lcl_a DEFINITION.
  PUBLIC SECTION.
    INTERFACES zif_greeter.
    METHODS go.
ENDCLASS.
CLASS lcl_a IMPLEMENTATION.
  METHOD go.
    DATA(lv_text) = |Hello { sy-uname }|.
  ENDMETHOD.
ENDCLASS.
";
    let result = extract("src/zlocal.prog.abap", source);
    find(&result, NodeKind::Class, "lcl_a");
    find(&result, NodeKind::Method, "go");
}

#[test]
fn class_interfaces_support_chains_comments_and_mixed_case() {
    let source = r#"CLASS lcl_example DEFINITION.
  PUBLIC SECTION.
    INTERFACES zif_one.
    interfaces: ZIF_TWO, " explanatory comment with a period.
                zif_three.
    "! INTERFACES zif_ignored.
ENDCLASS.
"#;
    let result = extract("src/zlocal.prog.abap", source);
    let class = find(&result, NodeKind::Class, "lcl_example");
    let interfaces: Vec<_> = result
        .unresolved_refs
        .iter()
        .filter(|reference| reference.reference_kind == EdgeKind::Implements)
        .map(|reference| {
            assert_eq!(reference.from_node_id, class.id);
            reference.reference_name.as_str()
        })
        .collect();
    assert_eq!(interfaces, ["zif_one", "zif_two", "zif_three"]);
}

#[test]
fn recovering_a_chained_interface_constant_does_not_rename_the_interface() {
    let source = "\
INTERFACE zif_steps PUBLIC.
  CONSTANTS: BEGIN OF gc_step,
      early TYPE i VALUE 1,
      later TYPE i VALUE 2,
    END OF gc_step.
  METHODS run.
ENDINTERFACE.
";
    let result = extract("src/zif_steps.intf.abap", source);
    find(&result, NodeKind::Interface, "zif_steps");
    assert!(find(&result, NodeKind::Method, "run")
        .qualified_name
        .ends_with("::zif_steps::run"));
}

async fn fixture() -> (TempDir, TokenSave) {
    let dir = TempDir::new().unwrap();
    let project = dir.path();
    let src = project.join("src");
    fs::create_dir_all(&src).unwrap();
    for (name, source) in [
        ("zcl_base.clas.abap", BASE_CLASS),
        ("zcl_derived.clas.abap", DERIVED_CLASS),
        ("zcl_logger.clas.abap", LOGGER_CLASS),
        ("zif_greeter.intf.abap", INTERFACE),
        ("zfg_mail.fugr.z_send_mail.abap", FUNCTION_MODULE),
        ("zdemo.prog.abap", REPORT),
        ("zcl_pdf.clas.abap", PDF_CLASS),
        ("zcl_pdf_demo.clas.abap", PDF_DEMO),
        (
            "zcl_consumer.clas.abap",
            "CLASS zcl_consumer DEFINITION.\nPUBLIC SECTION.\nINTERFACES ZIF_GREETER.\nENDCLASS.\n",
        ),
    ] {
        fs::write(src.join(name), source).unwrap();
    }
    let cg = TokenSave::init(project).await.unwrap();
    cg.index_all().await.unwrap();
    (dir, cg)
}

#[tokio::test]
async fn functional_and_instance_calls_resolve_without_matching_attributes_or_other_classes() {
    let (_dir, cg) = fixture().await;
    let nodes = cg.get_all_nodes().await.unwrap();
    let demo = nodes
        .iter()
        .find(|node| node.qualified_name.ends_with("::zcl_pdf_demo::run"))
        .unwrap();
    let create = nodes
        .iter()
        .find(|node| node.qualified_name.ends_with("::zcl_pdf::create"))
        .unwrap();
    let add_page = nodes
        .iter()
        .find(|node| node.qualified_name.ends_with("::zcl_pdf::add_page"))
        .unwrap();
    let outbound = cg.get_outgoing_edges(&demo.id).await.unwrap();
    let calls: Vec<_> = outbound
        .iter()
        .filter(|edge| edge.kind == EdgeKind::Calls)
        .collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls
        .iter()
        .any(|edge| edge.target == create.id && edge.line == Some(6)));
    assert!(calls
        .iter()
        .any(|edge| edge.target == add_page.id && edge.line == Some(7)));
}

#[tokio::test]
async fn abap_implements_resolves_and_graph_lookup_accepts_uppercase() {
    let (_dir, cg) = fixture().await;
    let form = cg.get_nodes_by_qualified_name("LOG_IT").await.unwrap();
    assert!(form
        .iter()
        .any(|node| node.name == "log_it" && node.kind == NodeKind::Function));
    let consumer = cg
        .get_nodes_by_qualified_name("ZCL_CONSUMER")
        .await
        .unwrap();
    let interface = cg.get_nodes_by_qualified_name("ZIF_GREETER").await.unwrap();
    let edges = cg.get_outgoing_edges(&consumer[0].id).await.unwrap();
    assert!(edges
        .iter()
        .any(|edge| edge.kind == EdgeKind::Implements && edge.target == interface[0].id));
    assert!(!cg
        .get_nodes_by_qualified_name("ZCL_PDF_DEMO::RUN")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn references_resolve_across_files_and_case() {
    let (_dir, cg) = fixture().await;
    let nodes = cg.get_all_nodes().await.unwrap();
    let edges = cg.get_all_edges().await.unwrap();
    let id_of = |kind: NodeKind, name: &str, file: &str| {
        nodes
            .iter()
            .find(|n| n.kind == kind && n.name == name && n.file_path.ends_with(file))
            .unwrap_or_else(|| panic!("{kind:?} {name} in {file}"))
            .id
            .clone()
    };
    let has_edge = |kind: EdgeKind, source: &str, target: &str| {
        edges
            .iter()
            .any(|e| e.kind == kind && e.source == source && e.target == target)
    };

    let derived = id_of(NodeKind::Class, "zcl_derived", "zcl_derived.clas.abap");
    let base = id_of(NodeKind::Class, "zcl_base", "zcl_base.clas.abap");
    assert!(
        has_edge(EdgeKind::Extends, &derived, &base),
        "INHERITING FROM ZCL_BASE resolves to zcl_base"
    );

    let greet = id_of(NodeKind::Method, "greet", "zcl_derived.clas.abap");
    let send_mail = id_of(
        NodeKind::Function,
        "z_send_mail",
        "zfg_mail.fugr.z_send_mail.abap",
    );
    assert!(
        has_edge(EdgeKind::Calls, &greet, &send_mail),
        "CALL FUNCTION 'Z_SEND_MAIL' resolves to the function module"
    );

    let run = id_of(NodeKind::Method, "run", "zcl_derived.clas.abap");
    let log_message = id_of(NodeKind::Method, "log_message", "zcl_logger.clas.abap");
    assert!(
        has_edge(EdgeKind::Calls, &run, &log_message),
        "zcl_logger=>log_message( ) resolves to the static method"
    );

    let log_it = id_of(NodeKind::Function, "log_it", "zdemo.prog.abap");
    assert!(
        has_edge(EdgeKind::Calls, &send_mail, &log_it),
        "PERFORM log_it resolves to the form"
    );
}
