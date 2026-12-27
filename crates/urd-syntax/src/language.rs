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
    /// `CMake`.
    CMake,
    /// Common Lisp.
    CommonLisp,
    /// C++.
    Cpp,
    /// C#.
    CSharp,
    /// CSS.
    Css,
    /// CUDA.
    Cuda,
    /// D.
    D,
    /// Dart.
    Dart,
    /// Elixir.
    Elixir,
    /// Elm.
    Elm,
    /// Erlang.
    Erlang,
    /// Fish scripts.
    Fish,
    /// Fortran, free form.
    Fortran,
    /// F#.
    FSharp,
    /// F# signatures.
    FSharpSignature,
    /// Gleam.
    Gleam,
    /// GLSL shaders.
    Glsl,
    /// Go.
    Go,
    /// GraphQL.
    GraphQl,
    /// Groovy, and Gradle scripts.
    Groovy,
    /// Haskell.
    Haskell,
    /// HCL, and Terraform.
    Hcl,
    /// HLSL shaders.
    Hlsl,
    /// HTML.
    Html,
    /// INI files.
    Ini,
    /// Java.
    Java,
    /// JavaScript, with JSX.
    JavaScript,
    /// JSON, with comments.
    Json,
    /// Julia.
    Julia,
    /// Kotlin.
    Kotlin,
    /// Lua.
    Lua,
    /// Makefiles.
    Make,
    /// Markdown, its blocks.
    Markdown,
    /// MATLAB.
    Matlab,
    /// Nix.
    Nix,
    /// Objective-C.
    ObjectiveC,
    /// OCaml.
    OCaml,
    /// OCaml interfaces.
    OCamlInterface,
    /// Odin.
    Odin,
    /// Pascal.
    Pascal,
    /// PHP, in HTML.
    Php,
    /// PowerShell.
    PowerShell,
    /// Protocol Buffers.
    Proto,
    /// Python.
    Python,
    /// R.
    R,
    /// Racket.
    Racket,
    /// Ruby.
    Ruby,
    /// Rust.
    Rust,
    /// Scala.
    Scala,
    /// Scheme.
    Scheme,
    /// SCSS.
    Scss,
    /// Solidity.
    Solidity,
    /// SQL.
    Sql,
    /// Starlark, and Bazel files.
    Starlark,
    /// Swift.
    Swift,
    /// TOML.
    Toml,
    /// TypeScript with JSX.
    Tsx,
    /// TypeScript, without JSX.
    TypeScript,
    /// Typst.
    Typst,
    /// Verilog and `SystemVerilog`.
    Verilog,
    /// VHDL.
    Vhdl,
    /// XML.
    Xml,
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
        Language::CMake,
        Language::CommonLisp,
        Language::Cpp,
        Language::CSharp,
        Language::Css,
        Language::Cuda,
        Language::D,
        Language::Dart,
        Language::Elixir,
        Language::Elm,
        Language::Erlang,
        Language::Fish,
        Language::Fortran,
        Language::FSharp,
        Language::FSharpSignature,
        Language::Gleam,
        Language::Glsl,
        Language::Go,
        Language::GraphQl,
        Language::Groovy,
        Language::Haskell,
        Language::Hcl,
        Language::Hlsl,
        Language::Html,
        Language::Ini,
        Language::Java,
        Language::JavaScript,
        Language::Json,
        Language::Julia,
        Language::Kotlin,
        Language::Lua,
        Language::Make,
        Language::Markdown,
        Language::Matlab,
        Language::Nix,
        Language::ObjectiveC,
        Language::OCaml,
        Language::OCamlInterface,
        Language::Odin,
        Language::Pascal,
        Language::Php,
        Language::PowerShell,
        Language::Proto,
        Language::Python,
        Language::R,
        Language::Racket,
        Language::Ruby,
        Language::Rust,
        Language::Scala,
        Language::Scheme,
        Language::Scss,
        Language::Solidity,
        Language::Sql,
        Language::Starlark,
        Language::Swift,
        Language::Toml,
        Language::Tsx,
        Language::TypeScript,
        Language::Typst,
        Language::Verilog,
        Language::Vhdl,
        Language::Xml,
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
            Language::CMake => &Spec {
                name: "cmake",
                feature: "cmake",
                aliases: &[],
                extensions: &["cmake"],
                file_names: &["CMakeLists.txt"],
                table: tables::CMAKE,
            },
            Language::CommonLisp => &Spec {
                name: "commonlisp",
                feature: "commonlisp",
                aliases: &["lisp", "cl"],
                extensions: &["lisp", "lsp", "cl", "asd"],
                file_names: &[],
                table: tables::COMMONLISP,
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
            Language::Cuda => &Spec {
                name: "cuda",
                feature: "cuda",
                aliases: &["cu"],
                extensions: &["cu", "cuh"],
                file_names: &[],
                table: tables::CPP,
            },
            Language::D => &Spec {
                name: "d",
                feature: "d",
                aliases: &["dlang"],
                extensions: &["d", "di"],
                file_names: &[],
                table: tables::D,
            },
            Language::Dart => &Spec {
                name: "dart",
                feature: "dart",
                aliases: &[],
                extensions: &["dart"],
                file_names: &[],
                table: tables::DART,
            },
            Language::Elixir => &Spec {
                name: "elixir",
                feature: "elixir",
                aliases: &["ex"],
                extensions: &["ex", "exs"],
                file_names: &[],
                table: tables::ELIXIR,
            },
            Language::Elm => &Spec {
                name: "elm",
                feature: "elm",
                aliases: &[],
                extensions: &["elm"],
                file_names: &[],
                table: tables::ELM,
            },
            Language::Erlang => &Spec {
                name: "erlang",
                feature: "erlang",
                aliases: &["erl"],
                extensions: &["erl", "hrl"],
                file_names: &["rebar.config"],
                table: tables::ERLANG,
            },
            Language::Fish => &Spec {
                name: "fish",
                feature: "fish",
                aliases: &[],
                extensions: &["fish"],
                file_names: &[],
                table: tables::FISH,
            },
            Language::Fortran => &Spec {
                name: "fortran",
                feature: "fortran",
                aliases: &[],
                extensions: &["f90", "f95", "f03", "f08"],
                file_names: &[],
                table: tables::FORTRAN,
            },
            Language::FSharp => &Spec {
                name: "fsharp",
                feature: "fsharp",
                aliases: &["f#"],
                extensions: &["fs", "fsx"],
                file_names: &[],
                table: tables::FSHARP,
            },
            Language::FSharpSignature => &Spec {
                name: "fsharp-signature",
                feature: "fsharp",
                aliases: &["fsi"],
                extensions: &["fsi"],
                file_names: &[],
                table: tables::FSHARP_SIGNATURE,
            },
            Language::Gleam => &Spec {
                name: "gleam",
                feature: "gleam",
                aliases: &[],
                extensions: &["gleam"],
                file_names: &[],
                table: tables::GLEAM,
            },
            Language::Glsl => &Spec {
                name: "glsl",
                feature: "glsl",
                aliases: &[],
                extensions: &["glsl", "vert", "frag", "geom", "comp", "tesc", "tese"],
                file_names: &[],
                table: tables::C,
            },
            Language::Go => &Spec {
                name: "go",
                feature: "go",
                aliases: &["golang"],
                extensions: &["go"],
                file_names: &[],
                table: tables::GO,
            },
            Language::GraphQl => &Spec {
                name: "graphql",
                feature: "graphql",
                aliases: &["gql"],
                extensions: &["graphql", "gql", "graphqls"],
                file_names: &[],
                table: tables::GRAPHQL,
            },
            Language::Groovy => &Spec {
                name: "groovy",
                feature: "groovy",
                aliases: &["gradle"],
                extensions: &["groovy", "gradle", "gvy", "gy", "gsh"],
                file_names: &["Jenkinsfile"],
                table: tables::GROOVY,
            },
            Language::Haskell => &Spec {
                name: "haskell",
                feature: "haskell",
                aliases: &["hs"],
                extensions: &["hs"],
                file_names: &[],
                table: tables::HASKELL,
            },
            Language::Hcl => &Spec {
                name: "hcl",
                feature: "hcl",
                aliases: &["terraform", "tf"],
                extensions: &["hcl", "tf", "tfvars"],
                file_names: &[],
                table: tables::HCL,
            },
            Language::Hlsl => &Spec {
                name: "hlsl",
                feature: "hlsl",
                aliases: &[],
                extensions: &["hlsl", "hlsli"],
                file_names: &[],
                table: tables::CPP,
            },
            Language::Html => &Spec {
                name: "html",
                feature: "html",
                aliases: &[],
                extensions: &["html", "htm", "xhtml"],
                file_names: &[],
                table: tables::HTML,
            },
            Language::Ini => &Spec {
                name: "ini",
                feature: "ini",
                aliases: &[],
                extensions: &["ini", "cfg"],
                file_names: &[".editorconfig", ".gitconfig", ".gitmodules"],
                table: tables::INI,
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
            Language::Julia => &Spec {
                name: "julia",
                feature: "julia",
                aliases: &["jl"],
                extensions: &["jl"],
                file_names: &[],
                table: tables::JULIA,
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
            Language::Make => &Spec {
                name: "make",
                feature: "make",
                aliases: &["makefile"],
                extensions: &["mk", "mak", "make"],
                file_names: &["Makefile", "makefile", "GNUmakefile"],
                table: tables::MAKE,
            },
            Language::Markdown => &Spec {
                name: "markdown",
                feature: "markdown",
                aliases: &["md"],
                extensions: &["md", "markdown", "mkd"],
                file_names: &[],
                table: tables::MARKDOWN,
            },
            Language::Matlab => &Spec {
                name: "matlab",
                feature: "matlab",
                aliases: &[],
                extensions: &[],
                file_names: &[],
                table: tables::MATLAB,
            },
            Language::Nix => &Spec {
                name: "nix",
                feature: "nix",
                aliases: &[],
                extensions: &["nix"],
                file_names: &[],
                table: tables::NIX,
            },
            Language::ObjectiveC => &Spec {
                name: "objc",
                feature: "objc",
                aliases: &["objective-c", "objectivec"],
                extensions: &[],
                file_names: &[],
                table: tables::OBJC,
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
            Language::Odin => &Spec {
                name: "odin",
                feature: "odin",
                aliases: &[],
                extensions: &["odin"],
                file_names: &[],
                table: tables::ODIN,
            },
            Language::Pascal => &Spec {
                name: "pascal",
                feature: "pascal",
                aliases: &["delphi"],
                extensions: &["pas", "pp", "dpr", "lpr"],
                file_names: &[],
                table: tables::PASCAL,
            },
            Language::Php => &Spec {
                name: "php",
                feature: "php",
                aliases: &[],
                extensions: &["php", "phtml"],
                file_names: &[],
                table: tables::PHP,
            },
            Language::PowerShell => &Spec {
                name: "powershell",
                feature: "powershell",
                aliases: &["ps1", "pwsh"],
                extensions: &["ps1", "psm1", "psd1"],
                file_names: &[],
                table: tables::POWERSHELL,
            },
            Language::Proto => &Spec {
                name: "proto",
                feature: "proto",
                aliases: &["protobuf"],
                extensions: &["proto"],
                file_names: &[],
                table: tables::PROTO,
            },
            Language::Python => &Spec {
                name: "python",
                feature: "python",
                aliases: &["py", "python3"],
                extensions: &["py", "pyi", "pyw"],
                file_names: &["SConstruct", "SConscript"],
                table: tables::PYTHON,
            },
            Language::R => &Spec {
                name: "r",
                feature: "r",
                aliases: &[],
                extensions: &["r"],
                file_names: &[".Rprofile"],
                table: tables::R,
            },
            Language::Racket => &Spec {
                name: "racket",
                feature: "racket",
                aliases: &["rkt"],
                extensions: &["rkt", "rktl"],
                file_names: &[],
                table: tables::RACKET,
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
            Language::Scheme => &Spec {
                name: "scheme",
                feature: "scheme",
                aliases: &["scm"],
                extensions: &["scm", "ss", "sld", "sls"],
                file_names: &[],
                table: tables::SCHEME,
            },
            Language::Scss => &Spec {
                name: "scss",
                feature: "scss",
                aliases: &[],
                extensions: &["scss"],
                file_names: &[],
                table: tables::SCSS,
            },
            Language::Solidity => &Spec {
                name: "solidity",
                feature: "solidity",
                aliases: &["sol"],
                extensions: &["sol"],
                file_names: &[],
                table: tables::SOLIDITY,
            },
            Language::Sql => &Spec {
                name: "sql",
                feature: "sql",
                aliases: &[],
                extensions: &["sql"],
                file_names: &[],
                table: tables::SQL,
            },
            Language::Starlark => &Spec {
                name: "starlark",
                feature: "starlark",
                aliases: &["bazel", "bzl"],
                extensions: &["bzl", "star", "bazel"],
                file_names: &[
                    "BUILD",
                    "BUILD.bazel",
                    "WORKSPACE",
                    "WORKSPACE.bazel",
                    "MODULE.bazel",
                    "Tiltfile",
                ],
                table: tables::STARLARK,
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
            Language::Typst => &Spec {
                name: "typst",
                feature: "typst",
                aliases: &[],
                extensions: &["typ"],
                file_names: &[],
                table: tables::TYPST,
            },
            Language::Verilog => &Spec {
                name: "verilog",
                feature: "verilog",
                aliases: &["systemverilog"],
                extensions: &["v", "sv", "svh", "vh"],
                file_names: &[],
                table: tables::VERILOG,
            },
            Language::Vhdl => &Spec {
                name: "vhdl",
                feature: "vhdl",
                aliases: &[],
                extensions: &["vhd", "vhdl"],
                file_names: &[],
                table: tables::VHDL,
            },
            Language::Xml => &Spec {
                name: "xml",
                feature: "xml",
                aliases: &[],
                extensions: &[
                    "xml", "xsd", "xsl", "xslt", "svg", "xaml", "csproj", "fsproj", "vbproj",
                    "vcxproj", "props", "targets", "resx", "plist", "nuspec",
                ],
                file_names: &[],
                table: tables::XML,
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
    #[allow(
        clippy::too_many_lines,
        reason = "a table: one entry for each language"
    )]
    pub fn grammar(self) -> Option<tree_sitter::Language> {
        match self {
            #[cfg(feature = "bash")]
            Language::Bash => Some(tree_sitter_bash::LANGUAGE.into()),
            #[cfg(feature = "c")]
            Language::C => Some(tree_sitter_c::LANGUAGE.into()),
            #[cfg(feature = "cmake")]
            Language::CMake => Some(tree_sitter_cmake::LANGUAGE.into()),
            #[cfg(feature = "commonlisp")]
            Language::CommonLisp => Some(tree_sitter_commonlisp::LANGUAGE_COMMONLISP.into()),
            #[cfg(feature = "cpp")]
            Language::Cpp => Some(tree_sitter_cpp::LANGUAGE.into()),
            #[cfg(feature = "csharp")]
            Language::CSharp => Some(tree_sitter_c_sharp::LANGUAGE.into()),
            #[cfg(feature = "css")]
            Language::Css => Some(tree_sitter_css::LANGUAGE.into()),
            #[cfg(feature = "cuda")]
            Language::Cuda => Some(tree_sitter_cuda::LANGUAGE.into()),
            #[cfg(feature = "d")]
            Language::D => Some(tree_sitter_d::LANGUAGE.into()),
            #[cfg(feature = "dart")]
            Language::Dart => Some(tree_sitter_dart::LANGUAGE.into()),
            #[cfg(feature = "elixir")]
            Language::Elixir => Some(tree_sitter_elixir::LANGUAGE.into()),
            #[cfg(feature = "elm")]
            Language::Elm => Some(tree_sitter_elm::LANGUAGE.into()),
            #[cfg(feature = "erlang")]
            Language::Erlang => Some(tree_sitter_erlang::LANGUAGE.into()),
            #[cfg(feature = "fish")]
            Language::Fish => Some(tree_sitter_fish::language()),
            #[cfg(feature = "fortran")]
            Language::Fortran => Some(tree_sitter_fortran::LANGUAGE.into()),
            #[cfg(feature = "fsharp")]
            Language::FSharp => Some(tree_sitter_fsharp::LANGUAGE_FSHARP.into()),
            #[cfg(feature = "fsharp")]
            Language::FSharpSignature => Some(tree_sitter_fsharp::LANGUAGE_SIGNATURE.into()),
            #[cfg(feature = "gleam")]
            Language::Gleam => Some(tree_sitter_gleam::LANGUAGE.into()),
            #[cfg(feature = "glsl")]
            Language::Glsl => Some(tree_sitter_glsl::LANGUAGE_GLSL.into()),
            #[cfg(feature = "go")]
            Language::Go => Some(tree_sitter_go::LANGUAGE.into()),
            #[cfg(feature = "graphql")]
            Language::GraphQl => Some(tree_sitter_graphql::LANGUAGE.into()),
            #[cfg(feature = "groovy")]
            Language::Groovy => Some(tree_sitter_groovy::LANGUAGE.into()),
            #[cfg(feature = "haskell")]
            Language::Haskell => Some(tree_sitter_haskell::LANGUAGE.into()),
            #[cfg(feature = "hcl")]
            Language::Hcl => Some(tree_sitter_hcl::LANGUAGE.into()),
            #[cfg(feature = "hlsl")]
            Language::Hlsl => Some(tree_sitter_hlsl::LANGUAGE_HLSL.into()),
            #[cfg(feature = "html")]
            Language::Html => Some(tree_sitter_html::LANGUAGE.into()),
            #[cfg(feature = "ini")]
            Language::Ini => Some(tree_sitter_ini::LANGUAGE.into()),
            #[cfg(feature = "java")]
            Language::Java => Some(tree_sitter_java::LANGUAGE.into()),
            #[cfg(feature = "javascript")]
            Language::JavaScript => Some(tree_sitter_javascript::LANGUAGE.into()),
            #[cfg(feature = "json")]
            Language::Json => Some(tree_sitter_json::LANGUAGE.into()),
            #[cfg(feature = "julia")]
            Language::Julia => Some(tree_sitter_julia::LANGUAGE.into()),
            #[cfg(feature = "kotlin")]
            Language::Kotlin => Some(tree_sitter_kotlin_ng::LANGUAGE.into()),
            #[cfg(feature = "lua")]
            Language::Lua => Some(tree_sitter_lua::LANGUAGE.into()),
            #[cfg(feature = "make")]
            Language::Make => Some(tree_sitter_make::LANGUAGE.into()),
            #[cfg(feature = "markdown")]
            Language::Markdown => Some(tree_sitter_md::LANGUAGE.into()),
            #[cfg(feature = "matlab")]
            Language::Matlab => Some(tree_sitter_matlab::LANGUAGE.into()),
            #[cfg(feature = "nix")]
            Language::Nix => Some(tree_sitter_nix::LANGUAGE.into()),
            #[cfg(feature = "objc")]
            Language::ObjectiveC => Some(tree_sitter_objc::LANGUAGE.into()),
            #[cfg(feature = "ocaml")]
            Language::OCaml => Some(tree_sitter_ocaml::LANGUAGE_OCAML.into()),
            #[cfg(feature = "ocaml")]
            Language::OCamlInterface => Some(tree_sitter_ocaml::LANGUAGE_OCAML_INTERFACE.into()),
            #[cfg(feature = "odin")]
            Language::Odin => Some(tree_sitter_odin::LANGUAGE.into()),
            #[cfg(feature = "pascal")]
            Language::Pascal => Some(tree_sitter_pascal::LANGUAGE.into()),
            #[cfg(feature = "php")]
            Language::Php => Some(tree_sitter_php::LANGUAGE_PHP.into()),
            #[cfg(feature = "powershell")]
            Language::PowerShell => Some(tree_sitter_powershell::LANGUAGE.into()),
            #[cfg(feature = "proto")]
            Language::Proto => Some(tree_sitter_proto::LANGUAGE.into()),
            #[cfg(feature = "python")]
            Language::Python => Some(tree_sitter_python::LANGUAGE.into()),
            #[cfg(feature = "r")]
            Language::R => Some(tree_sitter_r::LANGUAGE.into()),
            #[cfg(feature = "racket")]
            Language::Racket => Some(tree_sitter_racket::LANGUAGE.into()),
            #[cfg(feature = "ruby")]
            Language::Ruby => Some(tree_sitter_ruby::LANGUAGE.into()),
            #[cfg(feature = "rust")]
            Language::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
            #[cfg(feature = "scala")]
            Language::Scala => Some(tree_sitter_scala::LANGUAGE.into()),
            #[cfg(feature = "scheme")]
            Language::Scheme => Some(tree_sitter_scheme::LANGUAGE.into()),
            // Its grammar's build script hands the C compiler a flag that Microsoft's
            // refuses.
            #[cfg(all(feature = "scss", not(target_env = "msvc")))]
            Language::Scss => Some(tree_sitter_scss::language()),
            #[cfg(feature = "solidity")]
            Language::Solidity => Some(tree_sitter_solidity::LANGUAGE.into()),
            #[cfg(feature = "sql")]
            Language::Sql => Some(tree_sitter_sequel::LANGUAGE.into()),
            #[cfg(feature = "starlark")]
            Language::Starlark => Some(tree_sitter_starlark::LANGUAGE.into()),
            #[cfg(feature = "swift")]
            Language::Swift => Some(tree_sitter_swift::LANGUAGE.into()),
            #[cfg(feature = "toml")]
            Language::Toml => Some(tree_sitter_toml_ng::LANGUAGE.into()),
            #[cfg(feature = "typescript")]
            Language::Tsx => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
            #[cfg(feature = "typescript")]
            Language::TypeScript => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
            #[cfg(feature = "typst")]
            Language::Typst => Some(tree_sitter_typst::LANGUAGE.into()),
            #[cfg(feature = "verilog")]
            Language::Verilog => Some(tree_sitter_verilog::LANGUAGE.into()),
            #[cfg(feature = "vhdl")]
            Language::Vhdl => Some(tree_sitter_vhdl::LANGUAGE.into()),
            #[cfg(feature = "xml")]
            Language::Xml => Some(tree_sitter_xml::LANGUAGE_XML.into()),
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
const AMBIGUOUS: &[(&str, &[Language])] = &[
    ("h", &[Language::C, Language::Cpp, Language::ObjectiveC]),
    ("m", &[Language::ObjectiveC, Language::Matlab]),
];
