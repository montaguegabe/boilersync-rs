mod common;

use boilersync_core::commands::push::{
    PushCandidate, PushDisposition, PushOptions, PushReport, push, report_to_text, reverse_interpolate_project_files,
};
use boilersync_core::error::Error;
use common::*;
use serde_json::json;

fn candidate<'a>(report: &'a PushReport, path: &str) -> &'a PushCandidate {
    report.files.iter().find(|file| file.path == path).unwrap_or_else(|| panic!("no candidate {path}: {report:?}"))
}

/// A parent/child chain and a project generated from the child, with one
/// parent-owned file changed, one new file and one deleted file.
fn drifted_project(fx: &Fixture) -> std::path::PathBuf {
    fx.write_template("parent", &[("common.txt.boilersync", "parent $${name_snake}\n")], None);
    fx.write_template(
        "child",
        &[("child.txt.boilersync", "child\n"), ("notes.starter.md", "edit me\n")],
        Some(json!({"extends": fx.template_ref("parent"), "skip_git": true})),
    );
    let target = fx.root.join("project");
    fx.init_project("child", &target, json!({"name_snake": "demo_project"}));
    write(&target.join("common.txt"), "updated demo_project\n");
    write(&target.join("docs/guide.md"), "new guide for demo_project\n");
    write(&target.join("notes.md"), "my notes\n");
    std::fs::remove_file(target.join("child.txt")).unwrap();
    target
}

#[test]
fn push_without_a_selection_only_reports_candidates() {
    let fx = fixture();
    let target = drifted_project(&fx);
    let report = push(&fx.paths(&target), &PushOptions::default()).unwrap();
    assert!(report.dry_run);
    assert!(report.template_repos.is_empty());

    let common = candidate(&report, "common.txt");
    assert_eq!(common.disposition, PushDisposition::Candidate);
    assert_eq!(common.change, "modified");
    assert_eq!(common.template_file, "common.txt.boilersync");
    assert!(common.template_ref.ends_with("#parent"), "{}", common.template_ref);

    let guide = candidate(&report, "docs/guide.md");
    assert_eq!(guide.disposition, PushDisposition::Candidate);
    assert_eq!(guide.change, "added");
    assert!(guide.template_ref.ends_with("#child"), "new files belong to the leaf template");

    assert_eq!(candidate(&report, "notes.md").disposition, PushDisposition::Starter);
    assert_eq!(candidate(&report, "child.txt").disposition, PushDisposition::Deleted);
    assert_eq!(read(&fx.repo_dir().join("parent/common.txt.boilersync")), "parent $${name_snake}\n");

    let text = report_to_text(&report);
    assert!(text.contains("Nothing was written"), "{text}");
    assert!(text.contains("modified common.txt -> common.txt.boilersync"), "{text}");
}

#[test]
fn push_files_writes_the_named_files_into_their_owning_templates() {
    let fx = fixture();
    let target = drifted_project(&fx);
    let options = PushOptions { files: vec!["common.txt".into(), "notes.md".into()], ..PushOptions::default() };
    let report = push(&fx.paths(&target), &options).unwrap();
    assert!(!report.dry_run);
    assert_eq!(report.pushed().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["common.txt", "notes.md"]);
    assert_eq!(report.template_repos, [fx.repo_dir()]);
    // Reverse interpolation restored the placeholder; the parent owns the file.
    assert_eq!(read(&fx.repo_dir().join("parent/common.txt.boilersync")), "updated $${name_snake}\n");
    assert!(!fx.repo_dir().join("child/common.txt.boilersync").exists());
    // An explicitly named starter-derived file goes back to its starter source.
    assert_eq!(read(&fx.repo_dir().join("child/notes.starter.md")), "my notes\n");
    assert!(!fx.repo_dir().join("child/docs/guide.md").exists(), "unselected files stay put");
    // The template checkout now shows the change for review.
    assert!(git(&fx.repo_dir(), &["status", "--porcelain"]).contains("parent/common.txt.boilersync"));

    let err = push(&fx.paths(&target), &PushOptions { files: vec!["unchanged.txt".into()], ..Default::default() })
        .unwrap_err()
        .to_string();
    assert!(err.contains("nothing to push"), "{err}");
    let err = push(&fx.paths(&target), &PushOptions { files: vec!["child.txt".into()], ..Default::default() })
        .unwrap_err()
        .to_string();
    assert!(err.contains("deletions are never pushed"), "{err}");
}

#[test]
fn push_all_skips_starter_and_deleted_files_unless_asked() {
    let fx = fixture();
    let target = drifted_project(&fx);
    let report = push(&fx.paths(&target), &PushOptions { all: true, ..Default::default() }).unwrap();
    assert_eq!(report.pushed().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["common.txt", "docs/guide.md"]);
    assert_eq!(read(&fx.repo_dir().join("child/docs/guide.md")), "new guide for $${name_snake}\n");
    assert!(fx.repo_dir().join("child/child.txt.boilersync").exists(), "deletions are not pushed");
    assert_eq!(read(&fx.repo_dir().join("child/notes.starter.md")), "edit me\n");

    let report =
        push(&fx.paths(&target), &PushOptions { all: true, include_starter: true, ..Default::default() }).unwrap();
    assert_eq!(read(&fx.repo_dir().join("child/notes.starter.md")), "my notes\n");
    assert!(report.pushed().any(|f| f.path == "notes.md"));
}

#[test]
fn push_refuses_block_based_sources_and_reports_them() {
    let fx = fixture();
    fx.write_template("parent", &[("README.md.boilersync", "Parent heading\n")], None);
    fx.write_template(
        "child",
        &[("README.md.boilersync", "$${% block readme %}\n$${ super() }\nChild extra\n$${% endblock %}\n")],
        Some(json!({"extends": fx.template_ref("parent"), "skip_git": true})),
    );
    let target = fx.root.join("project");
    fx.init_project("child", &target, json!({"name_snake": "demo"}));
    write(&target.join("README.md"), "Flattened output\n");

    let report = push(&fx.paths(&target), &PushOptions::default()).unwrap();
    assert_eq!(candidate(&report, "README.md").disposition, PushDisposition::Blocked);
    let report = push(&fx.paths(&target), &PushOptions { all: true, ..Default::default() }).unwrap();
    assert!(report.pushed().next().is_none());
    match push(&fx.paths(&target), &PushOptions { files: vec!["README.md".into()], ..Default::default() }) {
        Err(Error::Runtime(message)) => assert!(message.contains("block inheritance"), "{message}"),
        other => panic!("expected runtime error, got {other:?}"),
    }
}

#[test]
fn reverse_interpolation_restores_placeholders_in_names_and_content() {
    let fx = fixture();
    let project = fx.root.join("rev");
    write(
        &project.join("demo_app/demo_app_config.py"),
        "name = \"demo_app\"\ntitle = \"Demo App\"\nowner = \"Jane Doe\"\n",
    );
    write(&project.join(".boilersync"), "{}");
    let context = context(json!({
        "NAME_SNAKE": "demo_app", "NAME_PRETTY": "Demo App", "name_snake": "demo_app", "name_pretty": "Demo App",
        "author_name": "Jane Doe", "flag": true
    }));
    reverse_interpolate_project_files(&project, &context).unwrap();

    let file = project.join("NAME_SNAKE/NAME_SNAKE_config.py");
    assert!(file.exists(), "renamed file missing");
    assert_eq!(read(&file), "name = \"$${name_snake}\"\ntitle = \"$${name_pretty}\"\nowner = \"$${author_name}\"\n");
    assert_eq!(read(&project.join(".boilersync")), "{}");
}
