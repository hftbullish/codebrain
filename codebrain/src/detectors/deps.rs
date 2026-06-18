/// Extract import strings from file content based on file extension.
/// Returns raw import paths (not yet resolved to file paths).
pub fn extract_imports(content: &str, extension: &str) -> Vec<String> {
    match extension {
        "rs"             => extract_rust_imports(content),
        "ts" | "tsx"     => extract_ts_imports(content),
        "js" | "jsx"     => extract_js_imports(content),
        "py"             => extract_python_imports(content),
        "go"             => extract_go_imports(content),
        _                => Vec::new(),
    }
}

fn extract_rust_imports(content: &str) -> Vec<String> {
    let mut imports = Vec::new();
    for line in content.lines() {
        let t = line.trim();
        // use crate::foo::bar;  or  use super::foo;
        if t.starts_with("use ") || t.starts_with("pub use ") {
            let raw = t.trim_start_matches("pub ").trim_start_matches("use ");
            let raw = raw.trim_end_matches(';');
            // Split multi-imports: use foo::{a, b} → ["foo::a", "foo::b"]
            if raw.contains('{') {
                if let Some(prefix_end) = raw.find("::") {
                    let prefix = &raw[..prefix_end];
                    let inner_start = raw.find('{').unwrap_or(raw.len());
                    let inner_end   = raw.find('}').unwrap_or(raw.len());
                    if inner_start < inner_end {
                        let inner = &raw[inner_start + 1..inner_end];
                        for item in inner.split(',') {
                            let item = item.trim();
                            if !item.is_empty() && item != "_" {
                                imports.push(format!("{}::{}", prefix, item));
                            }
                        }
                    }
                }
            } else {
                imports.push(raw.to_string());
            }
        }
    }
    imports
}

fn extract_ts_imports(content: &str) -> Vec<String> {
    use regex::Regex;
    use std::sync::OnceLock;

    static TS_IMPORT: OnceLock<Regex> = OnceLock::new();
    let re = TS_IMPORT.get_or_init(|| {
        Regex::new(r#"(?:import|export)[^'"]*from\s+['"]([^'"]+)['"]"#).unwrap()
    });

    static TS_REQUIRE: OnceLock<Regex> = OnceLock::new();
    let re_req = TS_REQUIRE.get_or_init(|| {
        Regex::new(r#"require\s*\(\s*['"]([^'"]+)['"]\s*\)"#).unwrap()
    });

    let mut imports: Vec<String> = re.captures_iter(content)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect();

    imports.extend(
        re_req.captures_iter(content)
            .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
    );

    imports
}

fn extract_js_imports(content: &str) -> Vec<String> {
    // Same patterns as TS
    extract_ts_imports(content)
}

fn extract_python_imports(content: &str) -> Vec<String> {
    let mut imports = Vec::new();
    for line in content.lines() {
        let t = line.trim();
        if t.starts_with("from ") && t.contains(" import ") {
            let module = t.trim_start_matches("from ")
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
            imports.push(module);
        } else if t.starts_with("import ") {
            let module = t.trim_start_matches("import ")
                .split([',', ';'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            imports.push(module);
        }
    }
    imports
}

fn extract_go_imports(content: &str) -> Vec<String> {
    use regex::Regex;
    use std::sync::OnceLock;

    static GO_IMPORT: OnceLock<Regex> = OnceLock::new();
    let re = GO_IMPORT.get_or_init(|| {
        Regex::new(r#"["']([^"']+)["']"#).unwrap()
    });

    let mut in_import_block = false;
    let mut imports = Vec::new();

    for line in content.lines() {
        let t = line.trim();
        if t == "import (" { in_import_block = true; continue; }
        if in_import_block && t == ")" { in_import_block = false; continue; }

        if in_import_block {
            if let Some(cap) = re.captures(t) {
                imports.push(cap[1].to_string());
            }
        } else if t.starts_with("import ") {
            if let Some(cap) = re.captures(t) {
                imports.push(cap[1].to_string());
            }
        }
    }

    imports
}

/// Attempt to resolve a raw import string to a relative file path within the project.
/// Returns None if the import is external (e.g. a crate name, npm package).
pub fn resolve_import(
    import:    &str,
    from_file: &str,
    all_files: &[crate::collector::CollectedFile],
) -> Option<String> {
    // Internal Rust paths: crate::foo::bar → src/foo/bar.rs (heuristic)
    if import.starts_with("crate::") || import.starts_with("super::") {
        let path = import
            .trim_start_matches("crate::")
            .trim_start_matches("super::")
            .replace("::", "/");

        return all_files.iter()
            .find(|f| {
                let without_ext = f.relative.trim_end_matches(".rs");
                without_ext.ends_with(&path) || f.relative.contains(&path)
            })
            .map(|f| f.relative.clone());
    }

    // TypeScript / JavaScript: relative, root-relative, or `@/` alias.
    let files: Vec<String> = all_files.iter().map(|f| f.relative.clone()).collect();
    resolve_ts_import(import, from_file, &files)
}

/// Resolve a TypeScript/JavaScript import specifier to a project-relative file
/// path against a flat list of scanned file paths.
///
/// Handles relative (`./`, `../`), root-relative (`/`), and the conventional
/// `@/` → `src/` path alias (Next.js / Create-React-App / tsconfig default
/// `paths`). Returns `None` for bare package specifiers (e.g. `react`) and for
/// paths that don't match any scanned file.
pub fn resolve_ts_import(import: &str, from_file: &str, files: &[String]) -> Option<String> {
    let candidate_base = if let Some(rest) = import.strip_prefix("@/") {
        // `@/*` → `src/*`
        normalize_path(&format!("src/{rest}"))
    } else if import.starts_with('.') {
        let from_dir = std::path::Path::new(from_file)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        normalize_path(&format!("{}/{}", from_dir, import))
    } else if let Some(rest) = import.strip_prefix('/') {
        normalize_path(rest)
    } else {
        // Bare package specifier — external dependency, not a project file.
        return None;
    };

    let extensions = ["ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go"];

    // Direct file: `<base>.<ext>`
    for ext in &extensions {
        let candidate = format!("{candidate_base}.{ext}");
        if files.iter().any(|f| f == &candidate) {
            return Some(candidate);
        }
    }

    // Directory index: `<base>/index.<ext>`
    for ext in &extensions {
        let candidate = format!("{candidate_base}/index.{ext}");
        if files.iter().any(|f| f == &candidate) {
            return Some(candidate);
        }
    }

    // Exact path (import already carried an extension).
    if files.iter().any(|f| f == &candidate_base) {
        return Some(candidate_base);
    }

    None
}

fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            ".."  => { parts.pop(); }
            "."   => {}
            ""    => {}
            other => parts.push(other),
        }
    }
    parts.join("/")
}
