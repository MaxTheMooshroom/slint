// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
};

use i_slint_compiler::ExperimentalFeatures;
use i_slint_compiler::diagnostics::BuildDiagnostics;
use i_slint_compiler::source_path::SourcePath;
use i_slint_live_preview::protocol::{
    LspToPreview, LspToPreviewMessage, PreviewTarget, SourceFileVersion,
};

async fn parse_source(
    include_paths: Vec<PathBuf>,
    library_paths: HashMap<String, PathBuf>,
    url: lsp_types::Url,
    source_code: String,
    style: String,
    experimental_features: ExperimentalFeatures,
    file_loader_fallback: impl Fn(
        SourcePath,
    ) -> core::pin::Pin<
        Box<
            dyn core::future::Future<Output = Option<std::io::Result<(SourceFileVersion, String)>>>,
        >,
    > + 'static,
) -> (BuildDiagnostics, crate::DocumentCache) {
    let config = {
        let mut tmp = crate::document_cache::CompilerConfiguration::default();
        if !style.is_empty() {
            tmp.compiler_config.style = Some(style);
        }
        tmp.compiler_config.include_paths = include_paths;
        tmp.compiler_config.library_paths = library_paths;
        tmp.compiler_config.experimental_features |= experimental_features;
        tmp.open_import_callback = Some(Rc::new(file_loader_fallback));
        // The preview's resource URL mapper is installed by the wasm application at
        // runtime, so it was never set when this fixture ran.
        tmp.compiler_config.resource_url_mapper = None;
        tmp
    };

    let mut document_cache = crate::DocumentCache::new(config);
    let mut diag = i_slint_compiler::diagnostics::BuildDiagnostics::default();

    document_cache.load_url(&url, None, source_code, &mut diag).await.unwrap();

    (diag, document_cache)
}

pub fn test_file_prefix() -> PathBuf {
    #[cfg(windows)]
    return std::path::PathBuf::from("Z:\\");
    #[cfg(not(windows))]
    return std::path::PathBuf::from("/");
}
pub fn main_test_file_name() -> SourcePath {
    test_file_name("test_data.slint")
}

pub fn test_file_name(name: &str) -> SourcePath {
    SourcePath::File(test_file_prefix().join(name))
}

pub type CapturedPreviewMessages = Rc<RefCell<Vec<LspToPreviewMessage>>>;

#[derive(Default)]
struct CapturePreview {
    messages: CapturedPreviewMessages,
}

impl LspToPreview for CapturePreview {
    fn send(&self, message: &LspToPreviewMessage) {
        self.messages.borrow_mut().push(message.clone());
    }

    fn preview_target(&self) -> PreviewTarget {
        PreviewTarget::Dummy
    }
}

pub fn preview_capture() -> (Rc<crate::LspToPreviews>, CapturedPreviewMessages) {
    let capture = CapturePreview::default();
    let messages = capture.messages.clone();
    (crate::LspToPreviews::with_one(capture), messages)
}

#[track_caller]
pub fn compile_test_with_sources(
    style: &str,
    code: HashMap<lsp_types::Url, String>,
    allow_warnings: bool,
) -> crate::DocumentCache {
    i_slint_backend_testing::init_no_event_loop();
    recompile_test_with_sources(style, code, allow_warnings, ExperimentalFeatures::default())
}

/// Like [`compile_test_with_sources`], but with experimental compiler features enabled.
#[track_caller]
pub fn compile_test_with_sources_experimental(
    style: &str,
    code: HashMap<lsp_types::Url, String>,
    allow_warnings: bool,
) -> crate::DocumentCache {
    i_slint_backend_testing::init_no_event_loop();
    recompile_test_with_sources(style, code, allow_warnings, ExperimentalFeatures::all())
}

#[track_caller]
pub fn recompile_test_with_edits(
    document_cache: &crate::DocumentCache,
    edited: &[crate::editing::text_edit::EditedText],
    allow_warnings: bool,
) -> crate::DocumentCache {
    let mut code: HashMap<lsp_types::Url, String> = document_cache
        .all_url_documents()
        .map(|(url, document)| (url, document.source_file.source().unwrap().to_string()))
        .collect();
    for edited_text in edited {
        code.insert(edited_text.url.clone(), edited_text.contents.clone());
    }
    let experimental_features =
        document_cache.compiler_configuration().compiler_config.experimental_features;
    recompile_test_with_sources("fluent", code, allow_warnings, experimental_features)
}

#[track_caller]
pub fn recompile_test_with_sources(
    style: &str,
    code: HashMap<lsp_types::Url, String>,
    allow_warnings: bool,
    experimental_features: ExperimentalFeatures,
) -> crate::DocumentCache {
    let code = Rc::new(code);

    let url = main_test_file_name().to_url().unwrap();
    let source_code = code.get(&url).unwrap().clone();
    let (diagnostics, type_loader) = spin_on::spin_on(parse_source(
        Vec::new(),
        std::collections::HashMap::new(),
        url,
        source_code.to_string(),
        style.to_string(),
        experimental_features,
        move |path| {
            let code = code.clone();
            let url = path.to_url();

            Box::pin(async move {
                if let Some(url) = url {
                    let Some(source) = code.get(&url) else {
                        return Some(Result::Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "path not found",
                        )));
                    };
                    Some(Ok((Some(23), source.clone())))
                } else {
                    Some(Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "URL conversion failed",
                    )))
                }
            })
        },
    ));

    tracing::debug!("Test source diagnostics:");
    for d in diagnostics.iter() {
        tracing::debug!("    {:?}: {d}", d.level());
    }
    assert!(!diagnostics.has_errors(), "{:#?}", diagnostics.to_string_vec());
    if !allow_warnings {
        assert!(diagnostics.is_empty(), "{:#?}", diagnostics.to_string_vec());
    }

    type_loader
}

/// Create an empty `DocumentCache`
pub fn empty_document_cache() -> crate::DocumentCache {
    let config = crate::document_cache::CompilerConfiguration {
        compiler_config: {
            let mut compiler_config =
                crate::document_cache::CompilerConfiguration::default().compiler_config;
            compiler_config.style = Some("fluent".to_string());
            compiler_config
        },
        ..Default::default()
    };
    crate::DocumentCache::new(config)
}

/// Create an empty `DocumentCache` with experimental features enabled.
pub fn empty_document_cache_with_experimental() -> crate::DocumentCache {
    let config = crate::document_cache::CompilerConfiguration {
        compiler_config: {
            let mut compiler_config =
                crate::document_cache::CompilerConfiguration::default().compiler_config;
            compiler_config.style = Some("fluent".to_string());
            compiler_config.experimental_features = ExperimentalFeatures::all();
            compiler_config
        },
        ..Default::default()
    };
    crate::DocumentCache::new(config)
}

/// Create an `EditorSession` around `document_cache` that sends nowhere.
pub fn session_with(document_cache: crate::DocumentCache) -> crate::EditorSession {
    crate::EditorSession::with_previews(
        document_cache,
        vec![crate::LspToPreviews::with_one(crate::DummyLspToPreview::default())],
    )
}

/// Create a `DocumentCache` with one document loaded into it.
pub fn loaded_document_cache(
    content: String,
) -> (crate::DocumentCache, lsp_types::Url, HashMap<lsp_types::Url, Vec<lsp_types::Diagnostic>>) {
    loaded_document_cache_with_file_name(content, "bar.slint")
}

pub fn loaded_document_cache_with_file_name(
    content: String,
    file_name: &str,
) -> (crate::DocumentCache, lsp_types::Url, HashMap<lsp_types::Url, Vec<lsp_types::Diagnostic>>) {
    load_content_with_document_cache(empty_document_cache(), content, file_name)
}

pub fn loaded_document_cache_with_experimental(
    content: String,
) -> (crate::DocumentCache, lsp_types::Url, HashMap<lsp_types::Url, Vec<lsp_types::Diagnostic>>) {
    load_content_with_document_cache(empty_document_cache_with_experimental(), content, "bar.slint")
}

fn load_content_with_document_cache(
    mut document_cache: crate::DocumentCache,
    content: String,
    file_name: &str,
) -> (crate::DocumentCache, lsp_types::Url, HashMap<lsp_types::Url, Vec<lsp_types::Diagnostic>>) {
    // Pre-load std-widgets.slint:
    spin_on::spin_on(document_cache.preload_builtins());

    let dummy_absolute_path = if cfg!(target_family = "windows") {
        format!("c://foo/{file_name}")
    } else {
        format!("/foo/{file_name}")
    };
    let url = SourcePath::new(dummy_absolute_path).to_url().unwrap();
    let mut session = session_with(document_cache);
    let (extra_files, diag) =
        spin_on::spin_on(session.load_document_impl(content, url.clone(), Some(42)));

    let diag = crate::editor_session::convert_diagnostics(
        &extra_files,
        diag,
        session.document_cache.format,
    );
    (session.document_cache, url, diag)
}

/// Create a `DocumentCache` with one comparatively complex test document loaded into it.
pub fn complex_document_cache()
-> (crate::DocumentCache, lsp_types::Url, HashMap<lsp_types::Url, Vec<lsp_types::Diagnostic>>) {
    loaded_document_cache(
            r#"import { LineEdit, Button, Slider, HorizontalBox, VerticalBox } from "std-widgets.slint";

component MainWindow inherits Window {
    property <duration> total-time: slider.value * 1s;
    property <duration> elapsed-time;

    callback tick(duration);
    tick(passed-time) => {
        elapsed-time += passed-time;
        elapsed-time = min(elapsed-time, total-time);
    }

    VerticalBox {
        HorizontalBox {
            padding-left: 0;
            Text { text: "Elapsed Time:"; }
            Rectangle {
                min-width: 200px;
                max-height: 30px;
                background: gray;
                Rectangle {
                    height: 100%;
                    width: parent.width * (elapsed-time/total-time);
                    background: lightblue;
                }
            }
        }
        Text{
            text: (total-time / 1s) + "s";
        }
        HorizontalBox {
            padding-left: 0;
            Text {
                text: "Duration:";
                vertical-alignment: center;
            }
            slider := Slider {
                maximum: 30s / 1s;
                value: 10s / 1s;
                changed(new-duration) => {
                    root.total-time = new-duration * 1s;
                    root.elapsed-time = min(root.elapsed-time, root.total-time);
                }
            }
        }
        Button {
            text: "Reset";
            clicked => {
                elapsed-time = 0
            }
        }
    }
}
            "#.to_string())
}

pub fn load(
    session: &mut crate::EditorSession,
    path: &Path,
    content: &str,
) -> (lsp_types::Url, HashMap<lsp_types::Url, Vec<lsp_types::Diagnostic>>) {
    let url = SourcePath::new(path).to_url().unwrap();

    let (main_file, diag) =
        spin_on::spin_on(session.load_document_impl(content.into(), url.clone(), Some(1)));

    (
        url,
        crate::editor_session::convert_diagnostics(&main_file, diag, session.document_cache.format),
    )
}

#[cfg(feature = "dynamic-roots")]
struct ModuleTraceSettings(Option<tracing::level_filters::LevelFilter>, HashMap<String, ModuleTraceSettings>);

/// Parses the `RUST_LOG` environment variable into a trie-like structure to track
/// the [`tracing::Level`] for this crate's modules.
///
/// Attempts to follow the conventions established by
/// [env_logger](https://docs.rs/env_logger/latest/env_logger):
/// 
/// `RUST_LOG=[<level>][,][<target>[=<level>]][,...]`
///
/// Where `<target>` is typically a crate identifier or module path.
///
/// # Examples
///
/// - `RUST_LOG=debug`
/// - `RUST_LOG=data=debug,hardware=trace`
/// - `RUST_LOG=data::hardware=debug`
/// - `RUST_LOG=off`
#[cfg(feature = "dynamic-roots")]
static MODULE_TRACE_SETTINGS: std::sync::LazyLock<ModuleTraceSettings> = std::sync::LazyLock::new(|| {
    const CRATE_NAME: &str = env!("CARGO_CRATE_NAME");

    let Some(rust_log) = std::env::var_os("RUST_LOG").map(|v| v.to_string_lossy().into_owned()) else {
        return ModuleTraceSettings(Some(tracing::level_filters::LevelFilter::OFF), HashMap::new());
    };

    let root_default = rust_log.split(",")
        .filter(|&item| !item.contains('='))
        .flat_map(|setting| setting.parse::<tracing::level_filters::LevelFilter>().ok())
        .next()
        .unwrap_or(tracing::level_filters::LevelFilter::OFF);

    let mut settings = ModuleTraceSettings(Some(root_default), std::collections::HashMap::new());

    for rule in rust_log.split(",") {
        let Some((module_path, level)) = rule.split_once("=") else {
            continue;
        };

        if !module_path.split("::").next().unwrap_or(module_path).eq(CRATE_NAME) {
            continue;
        }

        let Ok(level) = level.parse::<tracing::level_filters::LevelFilter>() else {
            continue;
        };

        let module = module_path.split("::").fold(&mut settings, |current, module| {
            if !current.1.contains_key(module) {
                current.1.insert(module.to_owned(), ModuleTraceSettings(None, std::collections::HashMap::new()));
            }
            current.1.get_mut(module).unwrap()
        });

        module.0 = Some(level);
    }

    settings
});

/// A testing utility for acting on traces during tests
#[cfg(feature = "dynamic-roots")]
pub(crate) struct TestSubscriber(std::sync::Arc<std::sync::RwLock<dyn std::io::Write + Send + Sync>>);

#[cfg(feature = "dynamic-roots")]
impl tracing::Subscriber for TestSubscriber {
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}

    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        let default = MODULE_TRACE_SETTINGS.0.unwrap();

        let Some(module_path) = meta.module_path() else {
            return default != tracing::level_filters::LevelFilter::OFF;
        };

        let last = module_path.split("::")
            .fold((default, &*MODULE_TRACE_SETTINGS), |(fallback, current), module| {
                (current.0.unwrap_or(fallback), current.1.get(module).unwrap_or(current))
            });

        *meta.level() <= last.1.0.unwrap_or(last.0)
    }
    
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn event(&self, event: &tracing::Event<'_>) {
        struct MessageVisitor(Option<String>);

        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = Some(format!("{value:?}"));
                }
            }

            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.0 = Some(value.to_owned());
                }
            }
        }

        let mut visitor = MessageVisitor(None);
        event.record(&mut visitor);

        let message: String = visitor.0.unwrap();

        let mut writer_guard = self.0.write().unwrap();
        writeln!(*writer_guard, "\n{message}").unwrap();
        writer_guard.flush().unwrap();
    }
}

#[cfg(feature = "dynamic-roots")]
impl TestSubscriber {
    #[track_caller]
    pub(crate) fn forward<T, F: FnOnce() -> T>(
        writer: impl std::io::Write + Send + Sync + 'static,
        f: F,
    ) -> T {
        tracing::subscriber::with_default(
            Self(std::sync::Arc::new(std::sync::RwLock::new(writer))),
            f,
        )
    }

    pub(crate) async fn forward_async<
        T,
        Fut: std::future::Future<Output = T>,
        F: FnOnce() -> Fut,
    >(
        writer: impl std::io::Write + Send + Sync + 'static,
        f: F,
    ) -> T {
        tracing::instrument::WithSubscriber::with_subscriber(
            f(),
            Self(std::sync::Arc::new(std::sync::RwLock::new(writer))),
        ).await
    }
}

#[cfg(feature = "dynamic-roots")]
#[allow(unused)]
macro_rules! forward_traces {
    ($level:path, $name:literal, stdout, || $f:expr $(,)?) => {
        crate::test::forward_traces!($level, $name, std::io::stdout(), || $f)
    };
    ($level:path, $name:literal, stderr, || $f:expr $(,)?) => {
        crate::test::forward_traces!($level, $name, std::io::stderr(), || $f)
    };
    ($level:path, $name:literal, $where:expr, || $f:expr $(,)?) => {
        crate::test::TestSubscriber::forward($where, || {
            let span = ::tracing::span!($level, $name);
            let _enter = span.enter();

            $f
        })
    };
    ($level:path, $name:literal, stdout, async || $f:expr $(,)?) => {
        crate::test::forward_traces!($level, $name, std::io::stdout(), async || $f)
    };
    ($level:path, $name:literal, stderr, async || $f:expr $(,)?) => {
        crate::test::forward_traces!($level, $name, std::io::stderr(), async || $f)
    };
    ($level:path, $name:literal, $where:expr, async || $f:expr $(,)?) => {
        crate::test::TestSubscriber::forward_async($where, async || {
            let span = ::tracing::span!($level, $name);
            let _enter = span.enter();

            $f
        })
    };
}

#[cfg(feature = "dynamic-roots")]
#[allow(unused)]
pub(crate) use forward_traces;
