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
    /// Shell scripts: Bash, and the POSIX shell.
    Bash,
    /// C.
    C,
    /// C++.
    Cpp,
    /// C#.
    CSharp,
    /// CSS.
    Css,
    /// Elixir.
    Elixir,
    /// Go.
    Go,
    /// Haskell.
    Haskell,
    /// HTML.
    Html,
    /// Java.
    Java,
    /// JavaScript, with JSX.
    JavaScript,
    /// JSON, with comments.
    Json,
    /// Kotlin.
    Kotlin,
    /// Lua.
    Lua,
    /// Markdown, its blocks.
    Markdown,
    /// OCaml.
    OCaml,
    /// OCaml interfaces.
    OCamlInterface,
    /// PHP, in HTML.
    Php,
    /// Python.
    Python,
    /// Ruby.
    Ruby,
    /// Rust.
    Rust,
    /// Scala.
    Scala,
    /// SQL.
    Sql,
    /// Swift.
    Swift,
    /// TOML.
    Toml,
    /// TypeScript with JSX.
    Tsx,
    /// TypeScript, without JSX.
    TypeScript,
    /// YAML.
    Yaml,
    /// Zig.
    Zig,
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
    pub const ALL: &'static [Language] = &[
        Language::Bash,
        Language::C,
        Language::Cpp,
        Language::CSharp,
        Language::Css,
        Language::Elixir,
        Language::Go,
        Language::Haskell,
        Language::Html,
        Language::Java,
        Language::JavaScript,
        Language::Json,
        Language::Kotlin,
        Language::Lua,
        Language::Markdown,
        Language::OCaml,
        Language::OCamlInterface,
        Language::Php,
        Language::Python,
        Language::Ruby,
        Language::Rust,
        Language::Scala,
        Language::Sql,
        Language::Swift,
        Language::Toml,
        Language::Tsx,
        Language::TypeScript,
        Language::Yaml,
        Language::Zig,
    ];

    #[allow(
        clippy::too_many_lines,
        reason = "a table: one entry for each language"
    )]
    fn spec(self) -> &'static Spec {
        match self {
            Language::Bash => &Spec {
                name: "bash",
                feature: "bash",
                aliases: &["sh", "shell", "zsh"],
                extensions: &["sh", "bash", "zsh", "ksh"],
                file_names: &[
                    ".bashrc",
                    ".bash_profile",
                    ".bash_aliases",
                    ".bash_logout",
                    ".profile",
                    ".zshrc",
                    ".zprofile",
                    ".zshenv",
                    "PKGBUILD",
                ],
                table: tables::BASH,
            },
            Language::C => &Spec {
                name: "c",
                feature: "c",
                aliases: &[],
                extensions: &["c"],
                file_names: &[],
                table: tables::C,
            },
            Language::Cpp => &Spec {
                name: "cpp",
                feature: "cpp",
                aliases: &["c++", "cxx"],
                extensions: &[
                    "cpp", "cc", "cxx", "c++", "hpp", "hh", "hxx", "h++", "ipp", "tpp", "inl",
                ],
                file_names: &[],
                table: tables::CPP,
            },
            Language::CSharp => &Spec {
                name: "csharp",
                feature: "csharp",
                aliases: &["c#", "cs"],
                extensions: &["cs", "csx"],
                file_names: &[],
                table: tables::CSHARP,
            },
            Language::Css => &Spec {
                name: "css",
                feature: "css",
                aliases: &[],
                extensions: &["css"],
                file_names: &[],
                table: tables::CSS,
            },
            Language::Elixir => &Spec {
                name: "elixir",
                feature: "elixir",
                aliases: &["ex"],
                extensions: &["ex", "exs"],
                file_names: &[],
                table: tables::ELIXIR,
            },
            Language::Go => &Spec {
                name: "go",
                feature: "go",
                aliases: &["golang"],
                extensions: &["go"],
                file_names: &[],
                table: tables::GO,
            },
            Language::Haskell => &Spec {
                name: "haskell",
                feature: "haskell",
                aliases: &["hs"],
                extensions: &["hs"],
                file_names: &[],
                table: tables::HASKELL,
            },
            Language::Html => &Spec {
                name: "html",
                feature: "html",
                aliases: &[],
                extensions: &["html", "htm", "xhtml"],
                file_names: &[],
                table: tables::HTML,
            },
            Language::Java => &Spec {
                name: "java",
                feature: "java",
                aliases: &[],
                extensions: &["java"],
                file_names: &[],
                table: tables::JAVA,
            },
            Language::JavaScript => &Spec {
                name: "javascript",
                feature: "javascript",
                aliases: &["js", "jsx", "node"],
                extensions: &["js", "mjs", "cjs", "jsx"],
                file_names: &[],
                table: tables::JAVASCRIPT,
            },
            Language::Json => &Spec {
                name: "json",
                feature: "json",
                aliases: &["jsonc"],
                extensions: &["json", "jsonc"],
                file_names: &[".babelrc", ".eslintrc", ".prettierrc"],
                table: tables::JSON,
            },
            Language::Kotlin => &Spec {
                name: "kotlin",
                feature: "kotlin",
                aliases: &["kt"],
                extensions: &["kt", "kts"],
                file_names: &[],
                table: tables::KOTLIN,
            },
            Language::Lua => &Spec {
                name: "lua",
                feature: "lua",
                aliases: &[],
                extensions: &["lua"],
                file_names: &[],
                table: tables::LUA,
            },
            Language::Markdown => &Spec {
                name: "markdown",
                feature: "markdown",
                aliases: &["md"],
                extensions: &["md", "markdown", "mkd"],
                file_names: &[],
                table: tables::MARKDOWN,
            },
            Language::OCaml => &Spec {
                name: "ocaml",
                feature: "ocaml",
                aliases: &["ml"],
                extensions: &["ml"],
                file_names: &[],
                table: tables::OCAML,
            },
            Language::OCamlInterface => &Spec {
                name: "ocaml-interface",
                feature: "ocaml",
                aliases: &["mli"],
                extensions: &["mli"],
                file_names: &[],
                table: tables::OCAML_INTERFACE,
            },
            Language::Php => &Spec {
                name: "php",
                feature: "php",
                aliases: &[],
                extensions: &["php", "phtml"],
                file_names: &[],
                table: tables::PHP,
            },
            Language::Python => &Spec {
                name: "python",
                feature: "python",
                aliases: &["py", "python3"],
                extensions: &["py", "pyi", "pyw"],
                file_names: &["SConstruct", "SConscript"],
                table: tables::PYTHON,
            },
            Language::Ruby => &Spec {
                name: "ruby",
                feature: "ruby",
                aliases: &["rb"],
                extensions: &["rb", "rake", "gemspec", "ru"],
                file_names: &[
                    "Rakefile",
                    "Gemfile",
                    "Guardfile",
                    "Podfile",
                    "Vagrantfile",
                    "Brewfile",
                ],
                table: tables::RUBY,
            },
            Language::Rust => &Spec {
                name: "rust",
                feature: "rust",
                aliases: &["rs"],
                extensions: &["rs"],
                file_names: &[],
                table: tables::RUST,
            },
            Language::Scala => &Spec {
                name: "scala",
                feature: "scala",
                aliases: &[],
                extensions: &["scala", "sc", "sbt"],
                file_names: &[],
                table: tables::SCALA,
            },
            Language::Sql => &Spec {
                name: "sql",
                feature: "sql",
                aliases: &[],
                extensions: &["sql"],
                file_names: &[],
                table: tables::SQL,
            },
            Language::Swift => &Spec {
                name: "swift",
                feature: "swift",
                aliases: &[],
                extensions: &["swift"],
                file_names: &[],
                table: tables::SWIFT,
            },
            Language::Toml => &Spec {
                name: "toml",
                feature: "toml",
                aliases: &[],
                extensions: &["toml"],
                file_names: &["Cargo.lock", "Pipfile", "poetry.lock"],
                table: tables::TOML,
            },
            Language::Tsx => &Spec {
                name: "tsx",
                feature: "typescript",
                aliases: &[],
                extensions: &["tsx"],
                file_names: &[],
                table: tables::TYPESCRIPT,
            },
            Language::TypeScript => &Spec {
                name: "typescript",
                feature: "typescript",
                aliases: &["ts"],
                extensions: &["ts", "mts", "cts"],
                file_names: &[],
                table: tables::TYPESCRIPT,
            },
            Language::Yaml => &Spec {
                name: "yaml",
                feature: "yaml",
                aliases: &["yml"],
                extensions: &["yaml", "yml"],
                file_names: &[],
                table: tables::YAML,
            },
            Language::Zig => &Spec {
                name: "zig",
                feature: "zig",
                aliases: &[],
                extensions: &["zig", "zon"],
                file_names: &[],
                table: tables::ZIG,
            },
        }
    }

    /// The grammar, if its feature is on.
    pub fn grammar(self) -> Option<tree_sitter::Language> {
        match self {
            #[cfg(feature = "bash")]
            Language::Bash => Some(tree_sitter_bash::LANGUAGE.into()),
            #[cfg(feature = "c")]
            Language::C => Some(tree_sitter_c::LANGUAGE.into()),
            #[cfg(feature = "cpp")]
            Language::Cpp => Some(tree_sitter_cpp::LANGUAGE.into()),
            #[cfg(feature = "csharp")]
            Language::CSharp => Some(tree_sitter_c_sharp::LANGUAGE.into()),
            #[cfg(feature = "css")]
            Language::Css => Some(tree_sitter_css::LANGUAGE.into()),
            #[cfg(feature = "elixir")]
            Language::Elixir => Some(tree_sitter_elixir::LANGUAGE.into()),
            #[cfg(feature = "go")]
            Language::Go => Some(tree_sitter_go::LANGUAGE.into()),
            #[cfg(feature = "haskell")]
            Language::Haskell => Some(tree_sitter_haskell::LANGUAGE.into()),
            #[cfg(feature = "html")]
            Language::Html => Some(tree_sitter_html::LANGUAGE.into()),
            #[cfg(feature = "java")]
            Language::Java => Some(tree_sitter_java::LANGUAGE.into()),
            #[cfg(feature = "javascript")]
            Language::JavaScript => Some(tree_sitter_javascript::LANGUAGE.into()),
            #[cfg(feature = "json")]
            Language::Json => Some(tree_sitter_json::LANGUAGE.into()),
            #[cfg(feature = "kotlin")]
            Language::Kotlin => Some(tree_sitter_kotlin_ng::LANGUAGE.into()),
            #[cfg(feature = "lua")]
            Language::Lua => Some(tree_sitter_lua::LANGUAGE.into()),
            #[cfg(feature = "markdown")]
            Language::Markdown => Some(tree_sitter_md::LANGUAGE.into()),
            #[cfg(feature = "ocaml")]
            Language::OCaml => Some(tree_sitter_ocaml::LANGUAGE_OCAML.into()),
            #[cfg(feature = "ocaml")]
            Language::OCamlInterface => Some(tree_sitter_ocaml::LANGUAGE_OCAML_INTERFACE.into()),
            #[cfg(feature = "php")]
            Language::Php => Some(tree_sitter_php::LANGUAGE_PHP.into()),
            #[cfg(feature = "python")]
            Language::Python => Some(tree_sitter_python::LANGUAGE.into()),
            #[cfg(feature = "ruby")]
            Language::Ruby => Some(tree_sitter_ruby::LANGUAGE.into()),
            #[cfg(feature = "rust")]
            Language::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
            #[cfg(feature = "scala")]
            Language::Scala => Some(tree_sitter_scala::LANGUAGE.into()),
            #[cfg(feature = "sql")]
            Language::Sql => Some(tree_sitter_sequel::LANGUAGE.into()),
            #[cfg(feature = "swift")]
            Language::Swift => Some(tree_sitter_swift::LANGUAGE.into()),
            #[cfg(feature = "toml")]
            Language::Toml => Some(tree_sitter_toml_ng::LANGUAGE.into()),
            #[cfg(feature = "typescript")]
            Language::Tsx => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
            #[cfg(feature = "typescript")]
            Language::TypeScript => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
            #[cfg(feature = "yaml")]
            Language::Yaml => Some(tree_sitter_yaml::LANGUAGE.into()),
            #[cfg(feature = "zig")]
            Language::Zig => Some(tree_sitter_zig::LANGUAGE.into()),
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
const AMBIGUOUS: &[(&str, &[Language])] = &[("h", &[Language::C, Language::Cpp])];
