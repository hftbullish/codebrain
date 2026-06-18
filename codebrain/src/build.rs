//! Assembles the `CodeGraph` from all extraction sources.
//!
//! The build pipeline merges three data streams into one `CodeGraph`:
//!
//! 1. **AST results** — `ExtractionResult`s from `extract::ast`.
//!    Function/struct/class nodes and import/call/contains edges with
//!    `EdgeConfidence::Extracted`.
//!
//! 2. **Detector overlays** — `RouteInfo` and `SchemaModel` from the existing
//!    regex detectors converted to `NodeType::Route` and `NodeType::Schema`
//!    nodes. These are inserted after AST nodes so they can share the same
//!    graph and be connected to handler functions.
//!
//! 3. **Semantic results** — `ExtractionResult`s from `extract::semantic`
//!    (empty in v1; merged transparently when non-empty).
//!
//! The merge order matters: AST nodes are added first. If a detector produces
//! a Route node whose file already has a function node of the same name, the
//! Route is added as a separate node and a `Contains` edge connects the
//! handler function to the route (heuristic, Inferred confidence).

use crate::extract::ExtractionResult;
use crate::model::CodeGraph;
use crate::types::{
    EdgeConfidence, EdgeKind, GraphEdge, GraphStore, NodeData, NodeType,
    RouteInfo, SchemaModel,
};

/// Build a `CodeGraph` from all extraction sources.
///
/// `ast_results` and `semantic_results` are (relative_path, ExtractionResult)
/// pairs. `routes` and `schemas` come from the existing detector pass.
pub fn build(
    ast_results:      Vec<(String, ExtractionResult)>,
    semantic_results: Vec<(String, ExtractionResult)>,
    routes:           &[RouteInfo],
    schemas:          &[SchemaModel],
) -> CodeGraph {
    let mut store = GraphStore::default();

    // Paths of every scanned file, captured before `ast_results` is consumed.
    // Used to resolve TS/JS import specifiers to real module nodes below.
    let all_paths: Vec<String> = ast_results.iter().map(|(f, _)| f.clone()).collect();

    // ── 1. Merge AST extraction results ──────────────────────────────────────
    for (_file, result) in ast_results {
        store.nodes.extend(result.nodes);
        store.edges.extend(result.edges);
    }

    // ── 2. Merge semantic extraction results (empty in v1) ───────────────────
    for (_file, result) in semantic_results {
        store.nodes.extend(result.nodes);
        store.edges.extend(result.edges);
    }

    // ── 2.5 Connect TS/JS import edges to real module nodes ───────────────────
    // The TS/JS AST walker emits import edges pointing at synthetic
    // `{specifier}::__module__` ids that are never created as nodes, so every
    // import edge was silently pruned by `CodeGraph::add_edge`. For a class-free
    // React/Next codebase that left the symbol graph with zero edges.
    //
    // Here we (a) add a Module node per TS/JS file so the `from` endpoint
    // exists, and (b) resolve each import specifier to a scanned file and
    // rewrite the edge's `to` endpoint to that file's module node. Specifiers
    // that don't resolve (bare npm packages) are left pointing at a non-existent
    // node and pruned, as before. Rust/Python/Go files are untouched.
    for path in &all_paths {
        if is_ts_js(path) {
            store.nodes.push(NodeData {
                id:        format!("{path}::__module__"),
                label:     path.clone(),
                node_type: NodeType::Module,
                file:      path.clone(),
                line:      0,
                community: 0,
            });
        }
    }
    for edge in store.edges.iter_mut() {
        if edge.kind != EdgeKind::Imports {
            continue;
        }
        let from_file = match edge.from_id.strip_suffix("::__module__") {
            Some(f) if is_ts_js(f) => f.to_string(),
            _ => continue,
        };
        let Some(raw) = edge.to_id.strip_suffix("::__module__") else {
            continue;
        };
        if let Some(resolved) = crate::detectors::deps::resolve_ts_import(raw, &from_file, &all_paths) {
            edge.to_id = format!("{resolved}::__module__");
        }
    }

    // ── 3. Overlay Route nodes from detector output ───────────────────────────
    for route in routes {
        let node_id = route_node_id(route);
        let label   = format!("{} {}", route.method, route.path);

        store.nodes.push(NodeData {
            id:        node_id.clone(),
            label,
            node_type: NodeType::Route,
            file:      route.file.clone(),
            line:      0,   // routes have no single line — they span a handler
            community: 0,
        });

        // Heuristic: connect the route node to any function node in the same
        // file whose name appears in the path tags. This is Inferred because
        // we cannot guarantee which function handles the route without the
        // framework's router registry.
        for tag in &route.tags {
            let candidate_id = format!("{}::{}", route.file, tag);
            store.edges.push(GraphEdge {
                from_id:    node_id.clone(),
                to_id:      candidate_id,
                kind:       EdgeKind::Contains,
                confidence: EdgeConfidence::Inferred(0.6),
            });
        }
    }

    // ── 4. Overlay Schema nodes from detector output ──────────────────────────
    for schema in schemas {
        let node_id = schema_node_id(schema);

        store.nodes.push(NodeData {
            id:        node_id,
            label:     schema.name.clone(),
            node_type: NodeType::Schema,
            file:      String::new(), // schemas span multiple files; file is ambiguous
            line:      0,
            community: 0,
        });
    }

    // ── 5. Deduplicate nodes (last-writer-wins by id) ─────────────────────────
    dedup_nodes(&mut store.nodes);

    CodeGraph::from_store(store)
}

/// True for TypeScript/JavaScript source extensions, where the import-edge
/// resolution and module-node overlay applies.
fn is_ts_js(path: &str) -> bool {
    matches!(
        path.rsplit('.').next(),
        Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs")
    )
}

/// Stable node ID for a route: encodes method + path to be unique.
pub fn route_node_id(route: &RouteInfo) -> String {
    format!(
        "{}::route::{}::{}",
        route.file,
        route.method.to_uppercase(),
        route.path
    )
}

/// Stable node ID for a schema model.
pub fn schema_node_id(schema: &SchemaModel) -> String {
    let table = schema
        .table_name
        .as_deref()
        .unwrap_or(&schema.name);
    format!("schema::{}", table.to_lowercase())
}

/// Remove duplicate nodes, keeping the last occurrence of each id.
/// "Last wins" means detector overlays (added last) take precedence over
/// placeholder nodes emitted by the AST walker for unresolved symbols.
fn dedup_nodes(nodes: &mut Vec<NodeData>) {
    let mut seen = std::collections::HashMap::<String, usize>::new();
    for (i, node) in nodes.iter().enumerate() {
        seen.insert(node.id.clone(), i);
    }
    // Keep only nodes at the winning indices, preserving order.
    let mut winning: std::collections::HashSet<usize> = seen.into_values().collect();
    let mut i = 0;
    nodes.retain(|_| {
        let keep = winning.remove(&i);
        i += 1;
        keep
    });
}
