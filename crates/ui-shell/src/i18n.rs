use fluent_bundle::{FluentArgs, FluentBundle, FluentResource, FluentValue};
use std::cell::RefCell;
use unic_langid::LanguageIdentifier;

const EN_FTL: &str = include_str!("../i18n/en/iris.ftl");
const JA_FTL: &str = include_str!("../i18n/ja/iris.ftl");

thread_local! {
    static I18N: RefCell<I18n> = RefCell::new(I18n::new(system_locale()));
}

struct I18n {
    locale: Locale,
    en: FluentBundle<FluentResource>,
    ja: FluentBundle<FluentResource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Locale {
    En,
    Ja,
}

impl Locale {
    fn from_tag(tag: &str) -> Self {
        if tag.to_ascii_lowercase().starts_with("ja") {
            Locale::Ja
        } else {
            Locale::En
        }
    }
}

pub fn initialize(locale_override: Option<&str>) {
    let locale = locale_override
        .map(Locale::from_tag)
        .unwrap_or_else(system_locale);
    I18N.with(|i18n| {
        i18n.borrow_mut().locale = locale;
    });
}

pub fn tr(key: &str) -> String {
    tr_args(key, None)
}

pub fn tr_args(key: &str, args: Option<&FluentArgs<'_>>) -> String {
    I18N.with(|i18n| i18n.borrow().format(key, args))
}

pub fn tr_with(key: &str, args: &[(&'static str, FluentValue<'_>)]) -> String {
    let mut fluent_args = FluentArgs::new();
    for (name, value) in args {
        fluent_args.set(*name, value.clone());
    }
    tr_args(key, Some(&fluent_args))
}

#[derive(Clone, Copy)]
pub(crate) struct LocaleSnapshot(Locale);

impl LocaleSnapshot {
    pub(crate) fn is_japanese(self) -> bool {
        self.0 == Locale::Ja
    }
}

pub(crate) fn capture_locale() -> LocaleSnapshot {
    I18N.with(|i18n| LocaleSnapshot(i18n.borrow().locale))
}

pub(crate) fn tr_with_locale(
    locale: LocaleSnapshot,
    key: &str,
    args: &[(&'static str, FluentValue<'_>)],
) -> String {
    let mut fluent_args = FluentArgs::new();
    for (name, value) in args {
        fluent_args.set(*name, value.clone());
    }
    I18N.with(|i18n| {
        i18n.borrow()
            .format_for_locale(locale.0, key, Some(&fluent_args))
    })
}

pub(crate) fn translations_of(key: &str) -> Vec<String> {
    I18N.with(|i18n| {
        let i18n = i18n.borrow();
        [&i18n.en, &i18n.ja]
            .into_iter()
            .filter_map(|bundle| i18n.format_from(bundle, key, None))
            .collect()
    })
}

pub fn is_japanese_locale() -> bool {
    I18N.with(|i18n| i18n.borrow().locale == Locale::Ja)
}

fn system_locale() -> Locale {
    sys_locale::get_locale()
        .as_deref()
        .map(Locale::from_tag)
        .unwrap_or(Locale::En)
}

impl I18n {
    fn new(locale: Locale) -> Self {
        Self {
            locale,
            en: build_bundle("en-US", EN_FTL),
            ja: build_bundle("ja-JP", JA_FTL),
        }
    }

    fn format(&self, key: &str, args: Option<&FluentArgs<'_>>) -> String {
        self.format_for_locale(self.locale, key, args)
    }

    fn format_for_locale(
        &self,
        locale: Locale,
        key: &str,
        args: Option<&FluentArgs<'_>>,
    ) -> String {
        let primary_bundle = match locale {
            Locale::En => &self.en,
            Locale::Ja => &self.ja,
        };
        self.format_from(primary_bundle, key, args)
            .or_else(|| self.format_from(&self.en, key, args))
            .unwrap_or_else(|| {
                #[cfg(not(test))]
                debug_assert!(false, "missing i18n key: {key}");
                key.to_string()
            })
    }

    fn format_from(
        &self,
        bundle: &FluentBundle<FluentResource>,
        key: &str,
        args: Option<&FluentArgs<'_>>,
    ) -> Option<String> {
        let message = bundle.get_message(key)?;
        let pattern = message.value()?;
        let mut errors = Vec::new();
        Some(
            bundle
                .format_pattern(pattern, args, &mut errors)
                .to_string(),
        )
    }
}

fn build_bundle(locale: &str, source: &str) -> FluentBundle<FluentResource> {
    let lang = locale
        .parse::<LanguageIdentifier>()
        .expect("bundled locale tag must be valid");
    let resource =
        FluentResource::try_new(source.to_string()).expect("bundled Fluent resource must parse");
    let mut bundle = FluentBundle::new(vec![lang]);
    bundle
        .add_resource(resource)
        .expect("bundled Fluent resource keys must be unique");
    bundle
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    /// Both catalogs must define the same messages with the same placeholders:
    /// a key present in one locale only, or a message that lost a `$variable`
    /// in translation, silently renders unformatted text at runtime.
    #[test]
    fn bundled_ftl_messages_match_in_keys_and_variables() {
        assert_eq!(ftl_messages(EN_FTL), ftl_messages(JA_FTL));
    }

    #[test]
    fn locale_override_selects_japanese() {
        let i18n = I18n::new(Locale::Ja);
        assert_eq!(i18n.format("settings-title", None), "\u{8a2d}\u{5b9a}");
    }

    #[test]
    fn drive_scope_help_matches_upload_support_and_picker_limit() {
        let i18n = I18n::new(Locale::En);
        let english = i18n.format("connections-drive-file-note", None);
        assert!(english.contains("uploads and folder creation"));
        assert!(english.contains("file picker"));
        assert!(english.contains("existing files may not appear"));
        assert!(!english.contains("does not yet create"));

        let japanese = i18n.format_for_locale(Locale::Ja, "connections-drive-file-note", None);
        assert!(japanese.contains("drive.file"));
        assert!(japanese.contains("\u{30A2}\u{30C3}\u{30D7}\u{30ED}\u{30FC}\u{30C9}"));
        assert!(
            japanese.contains("\u{30D5}\u{30A1}\u{30A4}\u{30EB}\u{9078}\u{629E}\u{753B}\u{9762}")
        );
        assert!(japanese.contains("\u{65E2}\u{5B58}\u{306E}\u{30D5}\u{30A1}\u{30A4}\u{30EB}\u{304C}\u{8868}\u{793A}\u{3055}\u{308C}\u{306A}\u{3044}"));

        let english_warning = i18n.format("connections-drive-full-warning", None);
        assert!(english_warning.contains("scope grants Iris permission"));
        assert!(english_warning.contains("Some of these operations are not yet available"));
        let japanese_warning =
            i18n.format_for_locale(Locale::Ja, "connections-drive-full-warning", None);
        assert!(japanese_warning.contains("drive"));
        assert!(japanese_warning
            .contains("\u{5229}\u{7528}\u{3067}\u{304D}\u{306A}\u{3044}\u{64CD}\u{4F5C}"));
    }

    #[test]
    fn sharepoint_scope_help_discloses_cross_site_content_read() {
        let i18n = I18n::new(Locale::En);
        let english = i18n.format("connections-sharepoint-permissions", None);
        assert!(english.contains("Sites.Read.All"));
        assert!(english.contains("read documents and list items"));
        assert!(english.contains("all site collections"));
        assert!(english.contains("not only the library you choose"));
        assert!(english.contains("does not narrow this Microsoft permission"));
        assert!(!english.contains("site metadata"));

        let japanese =
            i18n.format_for_locale(Locale::Ja, "connections-sharepoint-permissions", None);
        assert!(japanese.contains("Sites.Read.All"));
        assert!(japanese.contains("\u{30c9}\u{30ad}\u{30e5}\u{30e1}\u{30f3}\u{30c8}\u{3068}\u{30ea}\u{30b9}\u{30c8}\u{9805}\u{76ee}"));
        assert!(japanese.contains("\u{3059}\u{3079}\u{3066}\u{306e}\u{30b5}\u{30a4}\u{30c8} \u{30b3}\u{30ec}\u{30af}\u{30b7}\u{30e7}\u{30f3}"));
        assert!(japanese.contains("\u{9078}\u{629e}\u{3057}\u{305f}\u{30e9}\u{30a4}\u{30d6}\u{30e9}\u{30ea}\u{3060}\u{3051}\u{306b}\u{9650}\u{3089}\u{308c}\u{308b}\u{308f}\u{3051}\u{3067}\u{306f}\u{3042}\u{308a}\u{307e}\u{305b}\u{3093}"));
        assert!(japanese.contains("\u{30a2}\u{30af}\u{30bb}\u{30b9}\u{8a31}\u{53ef}\u{306f}\u{72ed}\u{307e}\u{308a}\u{307e}\u{305b}\u{3093}"));
    }

    #[test]
    fn captured_locale_formats_worker_errors_independently_of_worker_locale() {
        initialize(Some("ja-JP"));
        let locale = capture_locale();
        let expected = I18N.with(|i18n| {
            let mut args = FluentArgs::new();
            args.set("error", "worker failure");
            i18n.borrow()
                .format_for_locale(Locale::Ja, "connections-internal-error", Some(&args))
        });

        let worker = std::thread::spawn(move || {
            initialize(Some("en-US"));
            tr_with_locale(
                locale,
                "connections-internal-error",
                &[("error", "worker failure".into())],
            )
        });

        assert_eq!(worker.join().expect("worker should finish"), expected);
        initialize(None);
    }

    #[test]
    fn rust_string_literals_do_not_embed_japanese_text() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut violations = Vec::new();
        collect_japanese_string_literals(&src_dir, &mut violations);
        assert!(
            violations.is_empty(),
            "Japanese text must live in FTL resources, not Rust string literals:\n{}",
            violations.join("\n")
        );
    }

    /// Message key to the set of `$variables` its value and attributes use.
    fn ftl_messages(source: &str) -> BTreeMap<String, BTreeSet<String>> {
        let mut messages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut current: Option<String> = None;
        for line in source.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                current = None;
                continue;
            }
            if !line.starts_with(char::is_whitespace) {
                if let Some((key, value)) = line.split_once('=') {
                    let key = key.trim().to_string();
                    collect_ftl_variables(value, messages.entry(key.clone()).or_default());
                    current = Some(key);
                    continue;
                }
            }
            if let Some(variables) = current.as_ref().and_then(|key| messages.get_mut(key)) {
                collect_ftl_variables(line, variables);
            }
        }
        messages
    }

    fn collect_ftl_variables(text: &str, variables: &mut BTreeSet<String>) {
        for (index, ch) in text.char_indices() {
            if ch != '$' {
                continue;
            }
            let name: String = text[index + 1..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if name.starts_with(|c: char| c.is_ascii_alphabetic()) {
                variables.insert(name);
            }
        }
    }

    fn collect_japanese_string_literals(path: &Path, violations: &mut Vec<String>) {
        let entries = std::fs::read_dir(path).expect("source directory must be readable");
        for entry in entries {
            let entry = entry.expect("source directory entry must be readable");
            let path = entry.path();
            if path.is_dir() {
                collect_japanese_string_literals(&path, violations);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                let source = std::fs::read_to_string(&path).expect("source file must be readable");
                for (line, literal) in japanese_string_literals(&source) {
                    violations.push(format!("{}:{}: {}", path.display(), line, literal));
                }
            }
        }
    }

    fn japanese_string_literals(source: &str) -> Vec<(usize, String)> {
        let mut out = Vec::new();
        let mut chars = source.char_indices().peekable();
        let mut line = 1usize;
        let mut in_line_comment = false;
        let mut block_comment_depth = 0usize;

        while let Some((_, ch)) = chars.next() {
            if ch == '\n' {
                line += 1;
                in_line_comment = false;
                continue;
            }
            if in_line_comment {
                continue;
            }
            if block_comment_depth > 0 {
                if ch == '/' && chars.peek().is_some_and(|(_, next)| *next == '*') {
                    chars.next();
                    block_comment_depth += 1;
                } else if ch == '*' && chars.peek().is_some_and(|(_, next)| *next == '/') {
                    chars.next();
                    block_comment_depth -= 1;
                }
                continue;
            }
            if ch == '/' && chars.peek().is_some_and(|(_, next)| *next == '/') {
                chars.next();
                in_line_comment = true;
                continue;
            }
            if ch == '/' && chars.peek().is_some_and(|(_, next)| *next == '*') {
                chars.next();
                block_comment_depth = 1;
                continue;
            }
            if ch != '"' {
                continue;
            }

            let literal_line = line;
            let mut literal = String::new();
            let mut escaped = false;
            for (_, literal_ch) in chars.by_ref() {
                if literal_ch == '\n' {
                    line += 1;
                }
                if escaped {
                    escaped = false;
                    continue;
                }
                if literal_ch == '\\' {
                    escaped = true;
                    continue;
                }
                if literal_ch == '"' {
                    break;
                }
                literal.push(literal_ch);
            }
            if literal.chars().any(is_japanese_char) {
                out.push((literal_line, literal));
            }
        }

        out
    }

    fn is_japanese_char(ch: char) -> bool {
        matches!(
            ch,
            '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'
        )
    }
}
