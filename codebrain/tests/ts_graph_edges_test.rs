//! Regression tests for the TypeScript/JavaScript knowledge-graph edge gap.
//!
//! Before the fix, a class-free React/Next codebase produced a graph with
//! ZERO surviving edges because:
//!   1. import edges targeted synthetic `{path}::__module__` nodes that were
//!      never created, so `CodeGraph::add_edge` silently pruned every one;
//!   2. the `@/` path-alias (and even plain relative imports) never resolved
//!      to a real file node in the symbol graph;
//!   3. lowercase `const x = () => ...` declarations were dropped as nodes
//!      (only Uppercase names were captured), starving the graph further.

use codebrain::build;
use codebrain::collector::CollectedFile;
use codebrain::extract::lang::typescript;
use codebrain::extract::ExtractionResult;
use codebrain::graph::build as dep_build;
use std::path::PathBuf;

fn ast(file: &str, src: &str, tsx: bool) -> (String, ExtractionResult) {
    (file.to_string(), typescript::extract(src, file, tsx))
}

fn make_file(relative: &str, ext: &str, content: &str) -> CollectedFile {
    CollectedFile {
        path:      PathBuf::from(relative),
        relative:  relative.to_string(),
        extension: ext.to_string(),
        size:      content.len() as u64,
        content:   content.to_string(),
    }
}

// ── Fix 3: node starvation ──────────────────────────────────────────────────

#[test]
fn lowercase_const_arrow_is_a_node() {
    // Hooks and utilities (`const useThing = () => ...`, `const fmt = () => ...`)
    // are the bulk of a modern React codebase and must be graph nodes.
    let r = typescript::extract(
        "export const useThing = () => { return 1; };",
        "src/hooks.ts",
        false,
    );
    assert!(
        r.nodes.iter().any(|n| n.label == "useThing"),
        "lowercase const arrow should be captured as a node, got: {:?}",
        r.nodes.iter().map(|n| &n.label).collect::<Vec<_>>()
    );
}

// ── Fix 1+2: import edges survive AND connect across files ───────────────────

#[test]
fn alias_import_edge_connects_modules_in_symbol_graph() {
    let db   = ast("src/lib/db.ts", "export const db = {};", false);
    let user = ast(
        "src/user.ts",
        "import { db } from '@/lib/db';\nexport const X = () => db;",
        false,
    );

    let g = build::build(vec![db, user], vec![], &[], &[]);

    assert!(
        g.edge_count() >= 1,
        "@/ alias import edge should survive and connect the two modules, got {} edges",
        g.edge_count()
    );
}

#[test]
fn relative_import_edge_connects_modules_in_symbol_graph() {
    let db   = ast("src/db.ts", "export const db = {};", false);
    let user = ast(
        "src/user.ts",
        "import { db } from './db';\nexport const X = () => db;",
        false,
    );

    let g = build::build(vec![db, user], vec![], &[], &[]);

    assert!(
        g.edge_count() >= 1,
        "relative import edge should survive and connect the two modules, got {} edges",
        g.edge_count()
    );
}

// ── Fix 2: `@/` alias resolves in the file-level dependency graph (blast radius) ─

#[test]
fn alias_imports_resolve_in_dependency_graph() {
    let files = vec![
        make_file("src/lib/db.ts", "ts", "export const db = {};"),
        make_file("src/a.ts", "ts", "import { db } from '@/lib/db';"),
        make_file("src/b.ts", "ts", "import { db } from '@/lib/db';"),
    ];

    let g = dep_build(&files);

    let hot = g.hot_files.first().expect("db.ts should be a hot file via @/ imports");
    assert_eq!(hot.file, "src/lib/db.ts");
    assert_eq!(hot.imported_by, 2);
}
