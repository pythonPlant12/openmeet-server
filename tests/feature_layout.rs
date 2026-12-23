//! Feature layout: checks that every feature folder under `auth/`, `social/`, `rooms/`, and `admin/` keeps
//! the template in `docs/CODING_STANDARDS.md`. The compiler enforces feature boundaries only while each
//! `mod.rs` keeps `handlers`, `serializers`, `routes`, and `admin` private, so one `pub` keyword would
//! quietly remove a boundary. This test reads the source files; it builds nothing and needs no database.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use syn::{Item, ReturnType, Type, UseTree, Visibility};

/// Contexts are folders of features. They hold only `mod.rs`, `routes.rs`, and feature folders.
const CONTEXTS: &[&str] = &["social", "rooms"];

/// Top-level features that are not inside a context.
const TOP_LEVEL_FEATURES: &[&str] = &["auth", "admin"];

/// The file roles of a feature. A file that plays one of these roles always has this name.
const ROLE_FILES: &[&str] = &[
    "mod.rs",
    "routes.rs",
    "handlers.rs",
    "serializers.rs",
    "models.rs",
    "services.rs",
    "admin.rs",
    "extractors.rs",
];

/// Role modules that only their own feature may reach.
const PRIVATE_ROLES: &[&str] = &["handlers", "serializers", "routes", "admin"];

/// The only items a feature's `mod.rs` may re-export from its private role modules.
const ALLOWED_ROLE_REEXPORTS: &[&str] = &["routes::routes", "admin::admin_routes"];

/// Files for non-HTTP concerns, named by noun. Paths are relative to `src/`.
const NOUN_FILES: &[&str] = &[
    "auth/google.rs",
    "auth/guest_passes.rs",
    "auth/jwt.rs",
    "rooms/history/recorder.rs",
    "social/gifs/giphy.rs",
    "social/groups/access.rs",
    "social/groups/codes.rs",
    "social/groups/paging.rs",
    "social/groups/validation.rs",
    "social/link_previews/fetcher.rs",
    "social/messages/edits.rs",
    "social/messages/formatting.rs",
    "social/messages/recipients.rs",
    "social/users/avatars.rs",
    "social/users/deletion.rs",
];

/// Features nested inside another feature. Paths are relative to `src/`.
const NESTED_FEATURES: &[&str] = &[
    "auth/permissions",
    "social/conversations/shared_media",
    "social/groups/invitations",
    "social/groups/members",
    "social/messages/attachments",
];

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn relative(path: &Path) -> String {
    path.strip_prefix(src_dir())
        .expect("path is under src/")
        .to_string_lossy()
        .replace('\\', "/")
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    entries.sort();
    entries
}

/// Every module folder under the checked roots: the contexts, the features, and the nested features.
fn module_dirs() -> Vec<PathBuf> {
    fn walk(dir: PathBuf, dirs: &mut Vec<PathBuf>) {
        let children = sorted_entries(&dir);
        dirs.push(dir);
        for child in children.into_iter().filter(|path| path.is_dir()) {
            walk(child, dirs);
        }
    }

    let mut dirs = Vec::new();
    for root in CONTEXTS.iter().chain(TOP_LEVEL_FEATURES) {
        walk(src_dir().join(root), &mut dirs);
    }
    dirs
}

fn parse(path: &Path) -> syn::File {
    let source = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    syn::parse_file(&source)
        .unwrap_or_else(|error| panic!("cannot parse {}: {error}", path.display()))
}

fn existing_files(name: &str) -> Vec<PathBuf> {
    module_dirs()
        .into_iter()
        .map(|dir| dir.join(name))
        .filter(|path| path.is_file())
        .collect()
}

fn describe(item: &Item) -> String {
    match item {
        Item::Const(item) => format!("const {}", item.ident),
        Item::Enum(item) => format!("enum {}", item.ident),
        Item::Fn(item) => format!("fn {}", item.sig.ident),
        Item::Impl(_) => "an impl block".to_string(),
        Item::Macro(_) => "a macro invocation".to_string(),
        Item::Mod(item) => format!("inline mod {}", item.ident),
        Item::Static(item) => format!("static {}", item.ident),
        Item::Struct(item) => format!("struct {}", item.ident),
        Item::Trait(item) => format!("trait {}", item.ident),
        Item::Type(item) => format!("type {}", item.ident),
        Item::Use(_) => "a use item".to_string(),
        _ => "an item that is not a mod or use declaration".to_string(),
    }
}

/// The paths a `use` item names, such as `routes::routes` or `handlers::*`, without a leading `self`.
fn use_paths(tree: &UseTree) -> Vec<String> {
    fn collect(tree: &UseTree, prefix: Vec<String>, paths: &mut Vec<String>) {
        let mut prefix = prefix;
        match tree {
            UseTree::Path(path) => {
                if !(prefix.is_empty() && path.ident == "self") {
                    prefix.push(path.ident.to_string());
                }
                collect(&path.tree, prefix, paths);
            }
            UseTree::Name(name) => {
                prefix.push(name.ident.to_string());
                paths.push(prefix.join("::"));
            }
            UseTree::Rename(rename) => {
                prefix.push(rename.ident.to_string());
                paths.push(prefix.join("::"));
            }
            UseTree::Glob(_) => {
                prefix.push("*".to_string());
                paths.push(prefix.join("::"));
            }
            UseTree::Group(group) => {
                for tree in &group.items {
                    collect(tree, prefix.clone(), paths);
                }
            }
        }
    }

    let mut paths = Vec::new();
    collect(tree, Vec::new(), &mut paths);
    paths
}

fn is_pub_crate(visibility: &Visibility) -> bool {
    matches!(visibility, Visibility::Restricted(restricted)
        if restricted.in_token.is_none() && restricted.path.is_ident("crate"))
}

fn returns_router(output: &ReturnType) -> bool {
    match output {
        ReturnType::Type(_, ty) => match ty.as_ref() {
            Type::Path(path) => path
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "Router"),
            _ => false,
        },
        ReturnType::Default => false,
    }
}

fn assert_no_violations(rule: &str, violations: Vec<String>) {
    assert!(
        violations.is_empty(),
        "{rule} (see docs/CODING_STANDARDS.md):\n  {}",
        violations.join("\n  ")
    );
}

#[test]
fn mod_files_have_no_logic() {
    let mut violations = Vec::new();
    for path in existing_files("mod.rs") {
        for item in parse(&path).items {
            let declaration = match &item {
                Item::Use(_) => true,
                Item::Mod(module) => module.content.is_none(),
                _ => false,
            };
            if !declaration {
                violations.push(format!("{}: {}", relative(&path), describe(&item)));
            }
        }
    }
    assert_no_violations(
        "mod.rs may hold only mod declarations and re-exports",
        violations,
    );
}

#[test]
fn handlers_serializers_routes_and_admin_are_private() {
    let mut violations = Vec::new();
    for path in existing_files("mod.rs") {
        for item in parse(&path).items {
            match item {
                Item::Mod(module)
                    if PRIVATE_ROLES.iter().any(|role| module.ident == role)
                        && !matches!(module.vis, Visibility::Inherited) =>
                {
                    violations.push(format!(
                        "{}: `mod {}` must be private",
                        relative(&path),
                        module.ident
                    ));
                }
                Item::Use(use_item) if !matches!(use_item.vis, Visibility::Inherited) => {
                    for used in use_paths(&use_item.tree) {
                        let from_private_role = PRIVATE_ROLES
                            .iter()
                            .any(|role| used.split("::").next() == Some(role));
                        if from_private_role && !ALLOWED_ROLE_REEXPORTS.contains(&used.as_str()) {
                            violations.push(format!(
                                "{}: re-exports `{used}` from a private module",
                                relative(&path)
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    assert_no_violations(
        "handlers, serializers, routes, and admin must stay private to their feature",
        violations,
    );
}

#[test]
fn routes_files_hold_only_the_router() {
    let mut violations = Vec::new();
    for path in existing_files("routes.rs") {
        let mut router_functions = 0;
        for item in parse(&path).items {
            match &item {
                Item::Use(_) => {}
                Item::Fn(function)
                    if function.sig.ident == "routes"
                        && is_pub_crate(&function.vis)
                        && function.sig.inputs.is_empty()
                        && returns_router(&function.sig.output) =>
                {
                    router_functions += 1;
                }
                _ => violations.push(format!("{}: {}", relative(&path), describe(&item))),
            }
        }
        if router_functions != 1 {
            violations.push(format!(
                "{}: expected one `pub(crate) fn routes() -> Router<AppState>`, found {router_functions}",
                relative(&path)
            ));
        }
    }
    assert_no_violations(
        "routes.rs may hold only use items and one pub(crate) routes() function",
        violations,
    );
}

#[test]
fn file_names_are_roles_or_listed_exceptions() {
    let contexts: Vec<PathBuf> = CONTEXTS.iter().map(|name| src_dir().join(name)).collect();
    let mut violations = Vec::new();
    for dir in module_dirs() {
        let dir_name = relative(&dir);
        let is_context = contexts.contains(&dir);
        if !dir.join("mod.rs").is_file() {
            violations.push(format!("{dir_name}/: has no mod.rs"));
        }
        for entry in sorted_entries(&dir) {
            let name = relative(&entry);
            let file_name = entry
                .file_name()
                .expect("entry has a name")
                .to_string_lossy()
                .into_owned();
            let allowed = if entry.is_dir() {
                // A context's folders are its features; a folder inside a feature is a nested feature.
                is_context || NESTED_FEATURES.contains(&name.as_str())
            } else if is_context {
                file_name == "mod.rs" || file_name == "routes.rs"
            } else {
                ROLE_FILES.contains(&file_name.as_str()) || NOUN_FILES.contains(&name.as_str())
            };
            if !allowed {
                let kind = if entry.is_dir() {
                    "unlisted nested feature"
                } else {
                    "not a file role or a listed noun file"
                };
                violations.push(format!("{name}: {kind}"));
            }
        }
    }
    assert_no_violations(
        "feature files must be named by role or listed as an exception in this test",
        violations,
    );
}

#[test]
fn listed_exceptions_exist() {
    let missing: BTreeSet<&str> = NOUN_FILES
        .iter()
        .filter(|path| !src_dir().join(path).is_file())
        .chain(
            NESTED_FEATURES
                .iter()
                .filter(|path| !src_dir().join(path).is_dir()),
        )
        .copied()
        .collect();
    assert!(
        missing.is_empty(),
        "remove stale exceptions from tests/feature_layout.rs: {missing:?}"
    );
}
