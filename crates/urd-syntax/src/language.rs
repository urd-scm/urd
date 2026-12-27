//! The languages this crate knows: names, paths, grammars and tables.

use crate::Table;
use crate::tables;

/// A language this crate knows.
///
/// Every language is known by name and by path whatever the features. Its grammar is
/// built in only with the cargo feature of the same name as [`Language::feature`] says;
/// without it, [`Language::grammar`] is `None` and its merges are
/// [`NotHandled::LanguageNotBuilt`](crate::NotHandled::LanguageNotBuilt).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Language {
    /// Rust.
    Rust,
    /// TypeScript, without JSX.
    TypeScript,
    /// TypeScript with JSX.
    Tsx,
}

/// What this crate knows of a language, besides its grammar.
pub(crate) struct Spec {
    /// The name, lowercase: also the name of the cargo feature that builds the grammar in.
    name: &'static str,
    /// The cargo feature that builds the grammar in.
    feature: &'static str,
    /// Other names it answers to, lowercase.
    aliases: &'static [&'static str],
    /// The extensions of its files, lowercase, without the dot.
    extensions: &'static [&'static str],
    /// Whole names of its files.
    file_names: &'static [&'static str],
    /// The node kinds the merge treats in a special way.
    table: Table<'static>,
}

impl Language {
    /// Every language, in the order of their names.
    pub const ALL: &'static [Language] = &[Language::Rust, Language::Tsx, Language::TypeScript];

    fn spec(self) -> &'static Spec {
        match self {
            Language::Rust => &Spec {
                name: "rust",
                feature: "rust",
                aliases: &["rs"],
                extensions: &["rs"],
                file_names: &[],
                table: tables::RUST,
            },
            Language::TypeScript => &Spec {
                name: "typescript",
                feature: "typescript",
                aliases: &["ts"],
                extensions: &["ts", "mts", "cts"],
                file_names: &[],
                table: tables::TYPESCRIPT,
            },
            Language::Tsx => &Spec {
                name: "tsx",
                feature: "typescript",
                aliases: &[],
                extensions: &["tsx"],
                file_names: &[],
                table: tables::TYPESCRIPT,
            },
        }
    }

    /// The grammar, if its feature is on.
    pub fn grammar(self) -> Option<tree_sitter::Language> {
        match self {
            #[cfg(feature = "rust")]
            Language::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
            #[cfg(feature = "typescript")]
            Language::TypeScript => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
            #[cfg(feature = "typescript")]
            Language::Tsx => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// Whether the grammar is built in.
    pub fn is_built(self) -> bool {
        self.grammar().is_some()
    }

    /// The name, lowercase, such as `rust` or `cpp`.
    pub fn name(self) -> &'static str {
        self.spec().name
    }

    /// The cargo feature that builds the grammar in.
    pub fn feature(self) -> &'static str {
        self.spec().feature
    }

    /// The node kinds the merge treats in a special way.
    pub fn table(self) -> &'static Table<'static> {
        &self.spec().table
    }

    /// The extensions of its files, lowercase, without the dot.
    pub fn extensions(self) -> &'static [&'static str] {
        self.spec().extensions
    }

    /// The whole names of files in this language whatever their extension, such as
    /// `Makefile`.
    pub fn file_names(self) -> &'static [&'static str] {
        self.spec().file_names
    }

    /// The language of this name or alias, any case: `rust`, `rs`, `C++`, `cpp`.
    pub fn from_name(name: &str) -> Option<Language> {
        let name = name.to_ascii_lowercase();
        Self::ALL.iter().copied().find(|language| {
            let spec = language.spec();
            spec.name == name || spec.aliases.contains(&name.as_str())
        })
    }

    /// The language of a file, from its path: its whole name first (`Makefile`,
    /// `CMakeLists.txt`), then its extension, any case. When the extension could name
    /// several languages (`.h`), the first of [`Language::candidates_for_path`].
    ///
    /// The path may use `/` or `\` between its components.
    pub fn from_path(path: &str) -> Option<Language> {
        Self::candidates_for_path(path).first().copied()
    }

    /// The languages a file may be in, from its path, most likely first: none, one, or
    /// several for an extension several languages use (`.h` is C, C++ or Objective-C).
    pub fn candidates_for_path(path: &str) -> &'static [Language] {
        let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        if let Some(index) = Self::ALL
            .iter()
            .position(|language| language.spec().file_names.contains(&file_name))
        {
            return std::slice::from_ref(&Self::ALL[index]);
        }
        let Some((stem, extension)) = file_name.rsplit_once('.') else {
            return &[];
        };
        if stem.is_empty() {
            // A hidden file such as `.bashrc` has no extension: only whole names match.
            return &[];
        }
        let extension = extension.to_ascii_lowercase();
        if let Some((_, languages)) = AMBIGUOUS.iter().find(|(known, _)| *known == extension) {
            return languages;
        }
        match Self::ALL
            .iter()
            .position(|language| language.spec().extensions.contains(&extension.as_str()))
        {
            Some(index) => std::slice::from_ref(&Self::ALL[index]),
            None => &[],
        }
    }
}

/// Extensions that several languages use, with the languages to try, most likely first.
const AMBIGUOUS: &[(&str, &[Language])] = &[];
