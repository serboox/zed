use futures::FutureExt as _;
use gpui::{App, SharedString, UpdateGlobal};
use managed_resources::ManagedResourceStore;
use project::Fs;
use python::PyprojectTomlManifestProvider;
use rust::CargoManifestProvider;
use settings::{SemanticTokenRules, SettingsStore};
use smol::stream::StreamExt;
use std::sync::Arc;
use util::ResultExt;

pub use language::*;

use crate::{
    json::JsonTaskProvider,
    python::{BasedPyrightLspAdapter, PyreflyLspAdapter, RuffLspAdapter},
};

mod bash;
mod c;
mod cpp;
mod css;
mod eslint;
mod go;
mod json;
mod npm;
mod package_json;
mod python;
mod rust;
mod tailwind;
mod tailwindcss;
mod typescript;
mod vtsls;
mod without_a_server;
mod yaml;

pub(crate) use package_json::{PackageJson, PackageJsonData};

pub fn init(
    languages: Arc<LanguageRegistry>,
    fs: Arc<dyn Fs>,
    node: gpui::Entity<ManagedResourceStore>,
    cx: &mut App,
) {
    #[cfg(feature = "load-grammars")]
    languages.register_native_grammars(grammars::native_grammars());

    let bash_lsp_adapter = Arc::new(bash::BashLspAdapter::new(node.clone()));
    let c_lsp_adapter = Arc::new(c::CLspAdapter);
    let css_lsp_adapter = Arc::new(css::CssLspAdapter::new(node.clone()));
    let eslint_adapter = Arc::new(eslint::EsLintLspAdapter::new(node.clone(), fs.clone()));
    let go_context_provider = Arc::new(go::GoContextProvider);
    let go_lsp_adapter = Arc::new(go::GoLspAdapter);
    let json_context_provider = Arc::new(JsonTaskProvider);
    let json_lsp_adapter = Arc::new(json::JsonLspAdapter::new(languages.clone(), node.clone()));
    let node_version_lsp_adapter = Arc::new(json::NodeVersionAdapter);
    let py_lsp_adapter = Arc::new(python::PyLspAdapter::new());
    let ty_lsp_adapter = Arc::new(python::TyLspAdapter::new(fs.clone()));
    let python_context_provider = Arc::new(python::PythonContextProvider);
    let python_lsp_adapter = Arc::new(python::PyrightLspAdapter::new(node.clone()));
    let basedpyright_lsp_adapter = Arc::new(BasedPyrightLspAdapter::new(node.clone()));
    let ruff_lsp_adapter = Arc::new(RuffLspAdapter::new(fs.clone()));
    let pyrefly_lsp_adapter = Arc::new(PyreflyLspAdapter::new(fs.clone()));
    let python_toolchain_provider = Arc::new(python::PythonToolchainProvider::new(fs.clone()));
    let rust_context_provider = Arc::new(rust::RustContextProvider);
    let rust_lsp_adapter = Arc::new(rust::RustLspAdapter);
    let tailwind_adapter = Arc::new(tailwind::TailwindLspAdapter::new(node.clone()));
    let tailwindcss_adapter = Arc::new(tailwindcss::TailwindCssLspAdapter::new(node.clone()));
    let typescript_context = Arc::new(typescript::TypeScriptContextProvider::new(fs.clone()));
    let typescript_lsp_adapter = Arc::new(typescript::TypeScriptLspAdapter::new(
        node.clone(),
        fs.clone(),
    ));
    let vtsls_adapter = Arc::new(vtsls::VtslsLspAdapter::new(node.clone(), fs.clone()));
    let yaml_lsp_adapter = Arc::new(yaml::YamlLspAdapter::new(node));

    let built_in_languages = [
        LanguageInfo {
            name: "bash",
            context: Some(Arc::new(bash::bash_task_context())),
            adapters: vec![bash_lsp_adapter],
            ..Default::default()
        },
        LanguageInfo {
            name: "c",
            adapters: vec![c_lsp_adapter.clone()],
            context: Some(Arc::new(c::compiled_task_context("cc", c::C_MAIN))),
            ..Default::default()
        },
        LanguageInfo {
            name: "cpp",
            adapters: vec![c_lsp_adapter],
            context: Some(Arc::new(c::compiled_task_context("c++", c::CPP_MAIN))),
            semantic_token_rules: Some(cpp::semantic_token_rules()),
            ..Default::default()
        },
        LanguageInfo {
            name: "css",
            adapters: vec![css_lsp_adapter],
            ..Default::default()
        },
        LanguageInfo {
            name: "diff",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "env",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "go",
            adapters: vec![go_lsp_adapter.clone()],
            context: Some(go_context_provider.clone()),
            semantic_token_rules: Some(go::semantic_token_rules()),
            ..Default::default()
        },
        LanguageInfo {
            name: "gomod",
            adapters: vec![go_lsp_adapter.clone()],
            context: Some(go_context_provider.clone()),
            ..Default::default()
        },
        LanguageInfo {
            name: "gowork",
            adapters: vec![go_lsp_adapter],
            context: Some(go_context_provider),
            ..Default::default()
        },
        LanguageInfo {
            name: "java",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "csharp",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "php",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "ruby",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "swift",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "r",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "perl",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "fortran",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "pascal",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "asm",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "vb6",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "cobol",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "json",
            adapters: vec![json_lsp_adapter.clone(), node_version_lsp_adapter],
            context: Some(json_context_provider.clone()),
            ..Default::default()
        },
        LanguageInfo {
            name: "jsonc",
            adapters: vec![json_lsp_adapter],
            context: Some(json_context_provider),
            ..Default::default()
        },
        LanguageInfo {
            name: "markdown",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "markdown-inline",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "python",
            adapters: vec![
                basedpyright_lsp_adapter,
                ruff_lsp_adapter,
                ty_lsp_adapter,
                py_lsp_adapter,
                python_lsp_adapter,
                pyrefly_lsp_adapter,
            ],
            context: Some(python_context_provider),
            toolchain: Some(python_toolchain_provider),
            manifest_name: Some(SharedString::new_static("pyproject.toml").into()),
            semantic_token_rules: Some(python::semantic_token_rules()),
        },
        LanguageInfo {
            name: "rust",
            adapters: vec![rust_lsp_adapter],
            context: Some(rust_context_provider),
            manifest_name: Some(SharedString::new_static("Cargo.toml").into()),
            semantic_token_rules: Some(rust::semantic_token_rules()),
            ..Default::default()
        },
        LanguageInfo {
            name: "tsx",
            adapters: vec![typescript_lsp_adapter.clone(), vtsls_adapter.clone()],
            context: Some(typescript_context.clone()),
            ..Default::default()
        },
        LanguageInfo {
            name: "typescript",
            adapters: vec![typescript_lsp_adapter.clone(), vtsls_adapter.clone()],
            context: Some(typescript_context.clone()),
            ..Default::default()
        },
        LanguageInfo {
            name: "javascript",
            adapters: vec![typescript_lsp_adapter.clone(), vtsls_adapter.clone()],
            context: Some(typescript_context),
            ..Default::default()
        },
        LanguageInfo {
            name: "jsdoc",
            adapters: vec![typescript_lsp_adapter.clone(), vtsls_adapter.clone()],
            ..Default::default()
        },
        LanguageInfo {
            name: "regex",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "yaml",
            adapters: vec![yaml_lsp_adapter],
            ..Default::default()
        },
        // No adapter on purpose: a YAML language server reads a chart template
        // as YAML and calls every template action a fault.
        LanguageInfo {
            name: "helm",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "gitcommit",
            ..Default::default()
        },
        LanguageInfo {
            name: "sql",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "xml",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "proto",
            adapters: vec![],
            ..Default::default()
        },
        LanguageInfo {
            name: "zed-keybind-context",
            ..Default::default()
        },
    ];

    // A language is registered by name and its files are read from the
    // embedded set under that name. The two are written in different places,
    // so they can disagree -- and reading a name that is not there used to
    // take the whole editor down before it opened a window.
    let embedded = grammars::embedded_languages();
    for registration in built_in_languages {
        if !embedded.iter().any(|name| name == registration.name) {
            log::error!(
                "no embedded files for language {:?}; it will not be available",
                registration.name
            );
            continue;
        }
        register_language(
            &languages,
            registration.name,
            registration.adapters,
            registration.context,
            registration.toolchain,
            registration.manifest_name,
            registration.semantic_token_rules,
            cx,
        );
    }

    // Register globally available language servers.
    //
    // This will allow users to add support for a built-in language server (e.g., Tailwind)
    // for a given language via the `language_servers` setting:
    //
    // ```json
    // {
    //   "languages": {
    //     "My Language": {
    //       "language_servers": ["tailwindcss-language-server", "..."]
    //     }
    //   }
    // }
    // ```
    languages.register_available_lsp_adapter(
        LanguageServerName("tailwindcss-language-server".into()),
        tailwind_adapter.clone(),
    );
    languages.register_available_lsp_adapter(
        LanguageServerName("tailwindcss-intellisense-css".into()),
        tailwindcss_adapter,
    );
    languages.register_available_lsp_adapter(
        LanguageServerName("eslint".into()),
        eslint_adapter.clone(),
    );
    languages.register_available_lsp_adapter(LanguageServerName("vtsls".into()), vtsls_adapter);
    languages.register_available_lsp_adapter(
        LanguageServerName("typescript-language-server".into()),
        typescript_lsp_adapter,
    );

    // Register Tailwind for the existing languages that should have it by default.
    //
    // This can be driven by the `language_servers` setting once we have a way for
    // extensions to provide their own default value for that setting.
    let tailwind_languages = [
        "Astro",
        "CSS",
        "ERB",
        "HTML+ERB",
        "HEEx",
        "HTML",
        "JavaScript",
        "TypeScript",
        "PHP",
        "Svelte",
        "TSX",
        "Vue.js",
    ];

    for language in tailwind_languages {
        languages.register_lsp_adapter(language.into(), tailwind_adapter.clone());
    }

    let eslint_languages = ["TSX", "TypeScript", "JavaScript", "Vue.js", "Svelte"];
    for language in eslint_languages {
        languages.register_lsp_adapter(language.into(), eslint_adapter.clone());
    }

    let mut subscription = languages.subscribe();
    let mut prev_language_settings = languages.language_settings();

    cx.spawn(async move |cx| {
        while subscription.next().await.is_some() {
            let language_settings = languages.language_settings();
            if language_settings != prev_language_settings {
                cx.update(|cx| {
                    SettingsStore::update_global(cx, |settings, cx| {
                        settings
                            .set_extension_settings(
                                settings::ExtensionsSettingsContent {
                                    all_languages: language_settings.clone(),
                                },
                                cx,
                            )
                            .log_err();
                    });
                });
                prev_language_settings = language_settings;
            }
        }
        anyhow::Ok(())
    })
    .detach();
    let manifest_providers: [Arc<dyn ManifestProvider>; 2] = [
        Arc::from(CargoManifestProvider),
        Arc::from(PyprojectTomlManifestProvider),
    ];
    for provider in manifest_providers {
        project::ManifestProvidersStore::global(cx).register(provider);
    }
}

#[derive(Default)]
struct LanguageInfo {
    name: &'static str,
    adapters: Vec<Arc<dyn LspAdapter>>,
    context: Option<Arc<dyn ContextProvider>>,
    toolchain: Option<Arc<dyn ToolchainLister>>,
    manifest_name: Option<ManifestName>,
    semantic_token_rules: Option<SemanticTokenRules>,
}

fn register_language(
    languages: &LanguageRegistry,
    name: &'static str,
    adapters: Vec<Arc<dyn LspAdapter>>,
    context: Option<Arc<dyn ContextProvider>>,
    toolchain: Option<Arc<dyn ToolchainLister>>,
    manifest_name: Option<ManifestName>,
    semantic_token_rules: Option<SemanticTokenRules>,
    cx: &mut App,
) {
    let config = load_config(name);
    if let Some(rules) = &semantic_token_rules {
        SettingsStore::update_global(cx, |store, _| {
            store.set_language_semantic_token_rules(config.name.0.clone(), rules.clone());
        });
    }
    for adapter in adapters {
        languages.register_lsp_adapter(config.name.clone(), adapter);
    }
    languages.register_language(
        config.name.clone(),
        config.grammar.clone(),
        config.matcher.clone(),
        config.hidden,
        manifest_name.clone(),
        Arc::new(move || {
            let config = config.clone();
            let context = context.clone();
            let toolchain = toolchain.clone();
            let manifest_name = manifest_name.clone();
            async move {
                Ok(LoadedLanguage {
                    config,
                    queries: grammars::load_queries(name),
                    context_provider: context,
                    toolchain_provider: toolchain,
                    manifest_name,
                })
            }
            .boxed()
        }),
    );
}

#[cfg(any(test, feature = "test-support"))]
pub fn language(name: &str, grammar: tree_sitter::Language) -> Arc<Language> {
    Arc::new(
        Language::new(grammars::load_config(name), Some(grammar))
            .with_queries(grammars::load_queries(name))
            .unwrap(),
    )
}

fn load_config(name: &str) -> LanguageConfig {
    let grammars_loaded = cfg!(any(feature = "load-grammars", test));
    grammars::load_config_for_feature(name, grammars_loaded)
}

#[cfg(test)]
mod tests {
    use gpui::App;
    use language::{File, LanguageRegistry, TestFile};
    use settings::SettingsStore;
    use std::sync::Arc;
    use util::rel_path::rel_path;

    #[gpui::test]
    fn test_env_files_are_not_shell_scripts(cx: &mut App) {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);

        let registry = Arc::new(LanguageRegistry::test(cx.background_executor().clone()));
        registry.add(crate::language("env", tree_sitter_bash::LANGUAGE.into()));
        registry.add(crate::language("bash", tree_sitter_bash::LANGUAGE.into()));

        let language_of = |path: &str, cx: &App| {
            let file: Arc<dyn File> = Arc::new(TestFile {
                path: Arc::from(rel_path(path)),
                root_name: "zed".into(),
                local_root: None,
            });

            registry
                .language_for_file(&file, None, cx)
                .and_then(|id| registry.language_name_for_id(id))
        };

        assert_eq!(language_of(".env", cx), Some("Env".into()));
        assert_eq!(language_of(".envrc", cx), Some("Shell Script".into()));
        assert_eq!(language_of("deploy.sh", cx), Some("Shell Script".into()));
    }
}

#[cfg(test)]
mod languages_in_strings {
    use gpui::{AppContext as _, TestAppContext};
    use language::{Buffer, LanguageRegistry};
    use std::sync::Arc;

    const LANGUAGES: [&str; 10] = [
        "go",
        "python",
        "java",
        "csharp",
        "php",
        "ruby",
        "rust",
        "javascript",
        "typescript",
        "tsx",
    ];

    /// The expression by which the strings of a language are told to be SQL.
    fn told_to_be_sql_by(name: &str) -> String {
        let queries = grammars::load_queries(name)
            .injections
            .unwrap_or_else(|| panic!("{name} has injections"));
        let expressions: Vec<&str> = queries
            .lines()
            .filter_map(|line| line.trim().strip_prefix("(#match? @_begins "))
            .filter(|expression| expression.contains("name:"))
            .collect();
        let first = expressions.first().unwrap_or_else(|| panic!("{name}"));
        assert!(expressions.iter().all(|other| other == first), "{name}");
        first.to_string()
    }

    #[test]
    fn every_language_looks_for_the_same_sql() {
        for name in LANGUAGES {
            assert_eq!(told_to_be_sql_by(name), told_to_be_sql_by("go"), "{name}");
        }
    }

    async fn read_as_sql(name: &str, source: &str, cx: &mut TestAppContext) -> Vec<String> {
        read_as("sql", name, source, cx).await
    }

    /// The texts of `source` that are read as another language, each with what cuts it
    /// apart left out.
    async fn read_as(
        other: &str,
        name: &str,
        source: &str,
        cx: &mut TestAppContext,
    ) -> Vec<String> {
        let grammar = |name: &str| {
            // JavaScript is read by the grammar of its superset.
            let name = if name == "javascript" { "tsx" } else { name };
            grammars::native_grammars()
                .into_iter()
                .find(|(listed, _)| *listed == name)
                .unwrap_or_else(|| panic!("the grammar of {name}"))
                .1
        };
        let registry = Arc::new(LanguageRegistry::test(cx.executor()));
        let other = crate::language(other, grammar(other));
        registry.add(other.clone());
        let language = crate::language(name, grammar(name));
        registry.add(language.clone());
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(source, cx);
            buffer.set_language_registry(registry);
            buffer.set_language(Some(language), cx);
            buffer
        });
        cx.run_until_parked();
        buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            snapshot
                .syntax_layers()
                .filter(|layer| layer.language.name() == other.name())
                .map(|layer| {
                    let text: String = match layer.included_sub_ranges {
                        Some(pieces) => pieces
                            .iter()
                            .flat_map(|piece| snapshot.text_for_range(piece.clone()))
                            .collect(),
                        None => source
                            .get(layer.node().byte_range())
                            .unwrap_or_default()
                            .to_string(),
                    };
                    text.trim().to_string()
                })
                .collect()
        })
    }

    #[gpui::test]
    async fn a_statement_in_a_string_is_sql_in_every_language(cx: &mut TestAppContext) {
        for (name, source) in [
            (
                "go",
                "package a\nvar q = `SELECT id FROM t`\nvar w = \"select *, 1\"\nvar n = \"Select a file from the list\"\n",
            ),
            (
                "python",
                "q = \"\"\"SELECT id FROM t\"\"\"\nw = 'select *, 1'\nn = 'Select a file from the list'\n",
            ),
            (
                "java",
                "class A { String q = \"SELECT id FROM t\"; String w = \"select *, 1\"; String n = \"Select a file from the list\"; }",
            ),
            (
                "csharp",
                "class A { string q = \"SELECT id FROM t\"; string w = \"select *, 1\"; string n = \"Select a file from the list\"; }",
            ),
            (
                "php",
                "<?php $q = 'SELECT id FROM t'; $w = \"select *, 1\"; $n = 'Select a file from the list';",
            ),
            (
                "ruby",
                "q = 'SELECT id FROM t'\nw = \"select *, 1\"\nn = 'Select a file from the list'\n",
            ),
            (
                "rust",
                "fn a() { let q = r#\"SELECT id FROM t\"#; let w = \"select *, 1\"; let n = \"Select a file from the list\"; }",
            ),
            (
                "javascript",
                "const q = `SELECT id FROM t`; const w = 'select *, 1'; const n = 'Select a file from the list';",
            ),
            (
                "typescript",
                "const q = `SELECT id FROM t`; const w = 'select *, 1'; const n = 'Select a file from the list';",
            ),
            (
                "tsx",
                "const q = `SELECT id FROM t`; const w = 'select *, 1'; const n = 'Select a file from the list';",
            ),
        ] {
            assert_eq!(
                read_as_sql(name, source, cx).await,
                ["SELECT id FROM t", "select *, 1"],
                "{name}"
            );
        }
    }

    #[gpui::test]
    async fn a_statement_that_is_cut_apart_is_read_as_one(cx: &mut TestAppContext) {
        for (name, source, expected) in [
            (
                "go",
                r#"package a
var q = "SELECT a\nFROM t""#,
                "SELECT aFROM t",
            ),
            ("python", "q = f'SELECT {a} FROM t'\n", "SELECT  FROM t"),
            (
                "python",
                "# sql\nq = f'SELECT {a} FROM t'\n",
                "SELECT  FROM t",
            ),
            (
                "java",
                "class A { String q = \"\"\"\n  SELECT \"a\" FROM t\"\"\"; }",
                "SELECT \"a\" FROM t",
            ),
            (
                "csharp",
                "class A { string q = $\"SELECT {a} FROM t\"; }",
                "SELECT  FROM t",
            ),
            (
                "php",
                "<?php $q = \"SELECT $a, {$b->c}, \\n FROM t\";",
                "SELECT , ,  FROM t",
            ),
            ("ruby", "q = \"SELECT #{a} FROM t\"\n", "SELECT  FROM t"),
            (
                "rust",
                r#"fn a() { let q = "SELECT \"a\" FROM t"; }"#,
                "SELECT a FROM t",
            ),
            (
                "javascript",
                "const q = `SELECT ${a}, ${b} FROM ${t} WHERE id = ${id}`;",
                "SELECT ,  FROM  WHERE id =",
            ),
            (
                "typescript",
                "const q = `SELECT ${a} FROM t`;",
                "SELECT  FROM t",
            ),
            ("tsx", "const q = `SELECT ${a} FROM t`;", "SELECT  FROM t"),
        ] {
            assert_eq!(read_as_sql(name, source, cx).await, [expected], "{source}");
        }
    }

    #[gpui::test]
    async fn what_follows_an_unknown_piece_is_left_as_it_was(cx: &mut TestAppContext) {
        // The class constant is no piece the rule knows.
        let source = "<?php $q = \"SELECT {$a::B} FROM {$c} WHERE\";";
        assert_eq!(read_as_sql("php", source, cx).await, ["SELECT"]);
    }

    #[gpui::test]
    async fn heredocs_are_read_like_other_strings(cx: &mut TestAppContext) {
        for (name, source) in [
            ("php", "<?php $q = <<<SQL\nSELECT id FROM t\nSQL;\n"),
            ("php", "<?php $q = <<<'SQL'\nSELECT id FROM t\nSQL;\n"),
            ("ruby", "q = <<~SQL\n  SELECT id FROM t\nSQL\n"),
        ] {
            assert_eq!(
                read_as_sql(name, source, cx).await,
                ["SELECT id FROM t"],
                "{source}"
            );
        }
    }

    #[gpui::test]
    async fn json_in_a_string_is_json_where_its_quotes_are_not_escaped(cx: &mut TestAppContext) {
        const JSON: &str = r#"{"a": [1]}"#;
        for (name, source) in [
            (
                "go",
                format!("package a\nvar q = `{JSON}`\nvar n = \"{{a: 1}}\"\n"),
            ),
            ("python", format!("q = '{JSON}'\nn = '{{a: 1}}'\n")),
            (
                "java",
                format!("class A {{ String q = \"\"\"\n{JSON}\"\"\"; }}"),
            ),
            (
                "csharp",
                format!("class A {{ string q = \"\"\"{JSON}\"\"\"; }}"),
            ),
            ("php", format!("<?php $q = '{JSON}'; $n = '{{a}}';")),
            ("ruby", format!("q = '{JSON}'\nn = '{{a}}'\n")),
            (
                "rust",
                format!("fn a() {{ let q = r#\"{JSON}\"#; let n = \"{{a}}\"; }}"),
            ),
            (
                "javascript",
                format!("const q = `{JSON}`; const n = '{{a}}';"),
            ),
            (
                "typescript",
                format!("const q = `{JSON}`; const n = '{{a}}';"),
            ),
            ("tsx", format!("const q = `{JSON}`; const n = '{{a}}';")),
        ] {
            assert_eq!(read_as("json", name, &source, cx).await, [JSON], "{name}");
        }
        let escaped = "package a\nvar q = \"{\\\"a\\\": 1}\"\n";
        assert!(read_as("json", "go", escaped, cx).await.is_empty());
    }

    #[gpui::test]
    async fn patterns_and_the_steps_of_workflows_are_read_in_their_languages(
        cx: &mut TestAppContext,
    ) {
        let python = "import re\na = re.compile(r'^a+$')\nb = other.compile('b+')\n";
        assert_eq!(read_as("regex", "python", python, cx).await, ["^a+$"]);
        let java =
            "class A { Object a = Pattern.compile(\"^a+$\"); Object b = B.compile(\"b+\"); }";
        assert_eq!(read_as("regex", "java", java, cx).await, ["^a+$"]);

        let workflow =
            "steps:\n  - name: build it\n    run: make all\n  - run: |\n      echo one\n";
        let steps = read_as("bash", "yaml", workflow, cx).await;
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0], "make all");
        assert!(steps[1].ends_with("echo one"), "{steps:?}");
        let pipeline = "test:\n  script:\n    - make test\n  stage: check\n";
        assert_eq!(read_as("bash", "yaml", pipeline, cx).await, ["make test"]);
    }

    #[gpui::test]
    async fn sql_is_told_from_words_that_only_begin_like_it(cx: &mut TestAppContext) {
        let is_sql = async |text: &str, cx: &mut TestAppContext| {
            let source = format!("package a\nvar q = `{text}`\n");
            !read_as_sql("go", &source, cx).await.is_empty()
        };
        for text in [
            "-- name: ListOrders :many\nselect id from orders",
            "\n  -- all of them\n  SELECT 1",
            "/* all */ WITH a AS (SELECT 1) SELECT * FROM a",
            "SELECT ",
            "select o.id, o.total from orders o where o.id = 1",
            "select id from orders where id = ?",
            "select count(*) from t",
            "select id from shop.orders o order by id",
            "insert into orders (id) values (1)",
            "INSERT INTO orders VALUES (1)",
            "update orders set total = 1 where id = 2",
            "UPDATE orders o SET total = 1",
            "delete from orders where id = 1",
            "create table if not exists orders (id int)",
            "CREATE UNIQUE INDEX i ON orders (id)",
            "DROP TABLE orders",
            "alter table orders add column a int",
            "with recent as (select 1) select * from recent",
            "EXPLAIN ANALYZE SELECT 1",
            "TRUNCATE TABLE orders",
        ] {
            assert!(is_sql(text, cx).await, "{text:?} is SQL");
        }
        for text in [
            "",
            "Select an item from the list",
            "select one from the list below",
            "select red, green or blue",
            "Update the settings",
            "update the set of rules",
            "UPDATE AVAILABLE",
            "Delete from favourites",
            "delete from the list below",
            "Create table",
            "Create a new table (optional)",
            "with a heavy heart",
            "WITH LOVE",
            "WITHOUT ROWID",
            "SELECTED",
            "Insert into the document",
            "CREATE NEW FILE",
            "EXPLAIN THIS",
            "drop it here",
        ] {
            assert!(!is_sql(text, cx).await, "{text:?} is not SQL");
        }
    }
}
