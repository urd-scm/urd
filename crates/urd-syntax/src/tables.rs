//! The table of each language: plain data, read by the merge (see [`Table`]).
//!
//! Node kinds are named as each grammar's `node-types.json` names them. A test checks that
//! every name below is a named kind (or a field) of its grammar.

use crate::Table;

/// Rust: the items of a module, an `impl`, a trait, the fields of a struct and the
/// variants of an enum may stand in any order; items may stand in any order in a block.
pub(crate) const RUST: Table<'static> = Table {
    unordered: &[
        "source_file",
        "declaration_list",
        "field_declaration_list",
        "enum_variant_list",
        "use_list",
        "field_initializer_list",
        "where_clause",
        "trait_bounds",
    ],
    free: &[
        "attribute_item",
        "inner_attribute_item",
        "use_declaration",
        "extern_crate_declaration",
        "mod_item",
        "function_item",
        "function_signature_item",
        "struct_item",
        "enum_item",
        "union_item",
        "impl_item",
        "trait_item",
        "type_item",
        "const_item",
        "static_item",
        "macro_definition",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[
        "use_declaration",
        "extern_crate_declaration",
        "shorthand_field_initializer",
    ],
    keys: &[
        ("impl_item", &["trait", "type"]),
        ("field_initializer", &["field"]),
        ("match_arm", &["pattern"]),
        ("let_declaration", &["pattern"]),
    ],
    separators: &[
        ("source_file", "\n\n"),
        ("declaration_list", "\n\n"),
        ("field_declaration_list", ",\n"),
        ("enum_variant_list", ",\n"),
        ("use_list", ", "),
        ("field_initializer_list", ", "),
        ("arguments", ", "),
        ("parameters", ", "),
    ],
    layout_sensitive: false,
};

/// TypeScript and TSX: the members of a class, an interface, an enum and an object type,
/// the keys of an object and the names of an import may stand in any order; imports and
/// declarations may stand in any order among statements.
pub(crate) const TYPESCRIPT: Table<'static> = Table {
    unordered: &[
        "class_body",
        "interface_body",
        "object_type",
        "enum_body",
        "named_imports",
        "export_clause",
        "object",
        "object_pattern",
        "implements_clause",
    ],
    free: &[
        "import_statement",
        "export_statement",
        "function_declaration",
        "generator_function_declaration",
        "function_signature",
        "class_declaration",
        "abstract_class_declaration",
        "interface_declaration",
        "type_alias_declaration",
        "enum_declaration",
        "internal_module",
        "module",
        "ambient_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_statement"],
    keys: &[
        ("lexical_declaration", &["@first.name"]),
        ("variable_declaration", &["@first.name"]),
    ],
    separators: &[
        ("program", "\n\n"),
        ("class_body", "\n\n"),
        ("interface_body", "\n"),
        ("object_type", "\n"),
        ("enum_body", ",\n"),
        ("named_imports", ", "),
        ("object", ", "),
        ("arguments", ", "),
        ("formal_parameters", ", "),
    ],
    layout_sensitive: false,
};

/// JavaScript (and JSX): as TypeScript, without its types.
pub(crate) const JAVASCRIPT: Table<'static> = Table {
    unordered: &[
        "class_body",
        "object",
        "object_pattern",
        "named_imports",
        "export_clause",
    ],
    free: &[
        "import_statement",
        "export_statement",
        "function_declaration",
        "generator_function_declaration",
        "class_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_statement"],
    keys: &[
        ("lexical_declaration", &["@first.name"]),
        ("variable_declaration", &["@first.name"]),
    ],
    separators: &[
        ("program", "\n\n"),
        ("class_body", "\n\n"),
        ("named_imports", ", "),
        ("object", ", "),
        ("arguments", ", "),
        ("formal_parameters", ", "),
    ],
    layout_sensitive: false,
};

/// Python: the keys of a dictionary and the names a `from` import takes may stand in any
/// order; imports, functions and classes may stand in any order among statements.
pub(crate) const PYTHON: Table<'static> = Table {
    unordered: &["dictionary", "import_from_statement"],
    free: &[
        "import_statement",
        "import_from_statement",
        "future_import_statement",
        "function_definition",
        "class_definition",
        "decorated_definition",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_statement", "import_from_statement"],
    keys: &[("expression_statement", &["@first.left"])],
    separators: &[
        ("module", "\n\n"),
        ("dictionary", ", "),
        ("import_from_statement", ", "),
        ("argument_list", ", "),
        ("parameters", ", "),
    ],
    // Indentation makes the blocks.
    layout_sensitive: true,
};

/// Go: the imports of a group and the methods of an interface may stand in any order;
/// declarations at the top of a file and the fields of a struct may stand in any order.
pub(crate) const GO: Table<'static> = Table {
    unordered: &["import_spec_list", "interface_type"],
    free: &[
        "import_declaration",
        "function_declaration",
        "method_declaration",
        "type_declaration",
        "source_file/const_declaration",
        "source_file/var_declaration",
        "field_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_spec"],
    keys: &[
        ("method_declaration", &["receiver", "name"]),
        ("type_declaration", &["@first.name"]),
        ("const_declaration", &["@first.name"]),
        ("var_declaration", &["@first.name"]),
    ],
    separators: &[
        ("source_file", "\n\n"),
        ("import_spec_list", "\n\t"),
        ("field_declaration_list", "\n\t"),
        ("argument_list", ", "),
        ("parameter_list", ", "),
        ("literal_value", ", "),
    ],
    layout_sensitive: false,
};

/// Java: the members of a class, an interface and an annotation may stand in any order;
/// imports, types and the constants of an enum may stand in any order. A method is known
/// by its name and its parameters (overloads).
pub(crate) const JAVA: Table<'static> = Table {
    unordered: &["class_body", "interface_body", "annotation_type_body"],
    free: &[
        "import_declaration",
        "class_declaration",
        "interface_declaration",
        "enum_declaration",
        "record_declaration",
        "annotation_type_declaration",
        "enum_constant",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_declaration"],
    keys: &[
        ("method_declaration", &["name", "parameters"]),
        ("constructor_declaration", &["name", "parameters"]),
    ],
    separators: &[
        ("program", "\n\n"),
        ("class_body", "\n\n"),
        ("interface_body", "\n\n"),
        ("enum_body", ",\n"),
        ("argument_list", ", "),
        ("formal_parameters", ", "),
    ],
    layout_sensitive: false,
};

/// Kotlin: imports, classes, objects and functions may stand in any order (properties
/// keep theirs: they initialise in order). A function is known by its name and its
/// parameters (overloads).
pub(crate) const KOTLIN: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import",
        "class_declaration",
        "object_declaration",
        "function_declaration",
        "type_alias",
        "companion_object",
        "secondary_constructor",
        "enum_entry",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import"],
    keys: &[(
        "function_declaration",
        &["name", ":function_value_parameters"],
    )],
    separators: &[
        ("source_file", "\n\n"),
        ("class_body", "\n\n"),
        ("value_arguments", ", "),
        ("function_value_parameters", ", "),
    ],
    layout_sensitive: false,
};

/// Swift: imports, types, extensions, functions and initialisers may stand in any order
/// (stored properties keep theirs). An extension is known by its type and what it
/// conforms to.
pub(crate) const SWIFT: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import_declaration",
        "class_declaration",
        "protocol_declaration",
        "function_declaration",
        "typealias_declaration",
        "init_declaration",
        "protocol_function_declaration",
        "enum_entry",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_declaration"],
    keys: &[(
        "class_declaration",
        &["declaration_kind", "name", ":inheritance_specifier"],
    )],
    separators: &[
        ("source_file", "\n\n"),
        ("class_body", "\n\n"),
        ("value_arguments", ", "),
    ],
    layout_sensitive: false,
};

/// C: includes, macros, definitions, the members of a struct and the constants of an enum
/// may stand in any order; declarations too, at the top of a file (or inside an `#if`),
/// not among the statements of a function.
pub(crate) const C: Table<'static> = Table {
    unordered: &[],
    free: &[
        "preproc_include",
        "preproc_def",
        "preproc_function_def",
        "function_definition",
        "type_definition",
        "struct_specifier",
        "enum_specifier",
        "union_specifier",
        "field_declaration",
        "enumerator",
        "translation_unit/declaration",
        "preproc_if/declaration",
        "preproc_ifdef/declaration",
        "preproc_else/declaration",
        "declaration_list/declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["preproc_include"],
    keys: &[],
    separators: &[
        ("translation_unit", "\n\n"),
        ("field_declaration_list", "\n\t"),
        ("enumerator_list", ",\n\t"),
        ("argument_list", ", "),
        ("parameter_list", ", "),
        ("initializer_list", ", "),
    ],
    layout_sensitive: false,
};

/// C++: as C, with namespaces, classes, templates and `using`; a function is known by its
/// whole declarator, parameters included (overloads).
pub(crate) const CPP: Table<'static> = Table {
    unordered: &[],
    free: &[
        "preproc_include",
        "preproc_def",
        "preproc_function_def",
        "function_definition",
        "type_definition",
        "struct_specifier",
        "enum_specifier",
        "union_specifier",
        "class_specifier",
        "namespace_definition",
        "template_declaration",
        "alias_declaration",
        "using_declaration",
        "concept_definition",
        "field_declaration",
        "enumerator",
        "translation_unit/declaration",
        "preproc_if/declaration",
        "preproc_ifdef/declaration",
        "preproc_else/declaration",
        "declaration_list/declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["preproc_include", "using_declaration"],
    keys: &[
        ("function_definition", &["declarator"]),
        ("field_declaration", &["declarator"]),
    ],
    separators: &[
        ("translation_unit", "\n\n"),
        ("declaration_list", "\n\n"),
        ("field_declaration_list", "\n\t"),
        ("enumerator_list", ",\n\t"),
        ("argument_list", ", "),
        ("parameter_list", ", "),
        ("initializer_list", ", "),
    ],
    layout_sensitive: false,
};

/// C#: `using`s, namespaces, types, methods, properties and the members of an enum may
/// stand in any order (fields keep theirs). A method is known by its name and its
/// parameters (overloads).
pub(crate) const CSHARP: Table<'static> = Table {
    unordered: &[],
    free: &[
        "using_directive",
        "namespace_declaration",
        "class_declaration",
        "struct_declaration",
        "interface_declaration",
        "enum_declaration",
        "record_declaration",
        "delegate_declaration",
        "method_declaration",
        "constructor_declaration",
        "property_declaration",
        "event_declaration",
        "indexer_declaration",
        "operator_declaration",
        "enum_member_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["using_directive"],
    keys: &[
        ("method_declaration", &["name", "parameters"]),
        ("constructor_declaration", &["name", "parameters"]),
    ],
    separators: &[
        ("compilation_unit", "\n\n"),
        ("declaration_list", "\n\n"),
        ("enum_member_declaration_list", ",\n"),
        ("argument_list", ", "),
        ("parameter_list", ", "),
    ],
    layout_sensitive: false,
};

/// Ruby: methods, classes and modules may stand in any order, and so may `require`s and
/// mixins, which are calls; the pairs of a hash may stand in any order.
pub(crate) const RUBY: Table<'static> = Table {
    unordered: &["hash"],
    free: &["method", "singleton_method", "class", "module"],
    atomic: &[],
    free_by_text: &[(
        "call",
        &[
            "require *",
            "require(*",
            "require_relative*",
            "include *",
            "extend *",
            "prepend *",
        ],
    )],
    keyed_by_text: &[],
    keys: &[],
    separators: &[
        ("program", "\n\n"),
        ("body_statement", "\n\n"),
        ("hash", ", "),
        ("argument_list", ", "),
    ],
    layout_sensitive: false,
};

/// PHP: `use`s, functions, classes, interfaces, traits, enums and methods may stand in
/// any order.
pub(crate) const PHP: Table<'static> = Table {
    unordered: &[],
    free: &[
        "namespace_use_declaration",
        "function_definition",
        "class_declaration",
        "interface_declaration",
        "trait_declaration",
        "enum_declaration",
        "method_declaration",
        "use_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["namespace_use_declaration", "use_declaration"],
    keys: &[],
    separators: &[
        ("program", "\n\n"),
        ("declaration_list", "\n\n"),
        ("arguments", ", "),
        ("formal_parameters", ", "),
    ],
    layout_sensitive: false,
};

/// Scala: imports, classes, objects, traits, functions, enums, givens and extensions may
/// stand in any order (values keep theirs: they initialise in order). A function is known
/// by its name and its parameters (overloads).
pub(crate) const SCALA: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import_declaration",
        "class_definition",
        "object_definition",
        "trait_definition",
        "function_definition",
        "function_declaration",
        "enum_definition",
        "given_definition",
        "extension_definition",
        "type_definition",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_declaration"],
    keys: &[
        ("function_definition", &["name", "parameters"]),
        ("function_declaration", &["name", "parameters"]),
    ],
    separators: &[
        ("compilation_unit", "\n\n"),
        ("template_body", "\n\n"),
        ("arguments", ", "),
        ("parameters", ", "),
    ],
    // Scala 3 lets indentation make the blocks.
    layout_sensitive: true,
};

/// Haskell: imports and exports may stand in any order; so may signatures, functions,
/// types, classes and instances. The equations of one function keep their order: both
/// sides adding equations to one name is a conflict, for they share a key.
pub(crate) const HASKELL: Table<'static> = Table {
    unordered: &["imports", "exports"],
    free: &[
        "signature",
        "function",
        "bind",
        "data_type",
        "newtype",
        "class",
        "instance",
        "type_synonym",
        "type_family",
        "deriving_instance",
        "foreign_import",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import"],
    keys: &[],
    separators: &[
        ("imports", "\n"),
        ("declarations", "\n\n"),
        ("exports", ", "),
    ],
    // The layout rule: indentation makes the blocks.
    layout_sensitive: true,
};

/// OCaml: `open`s and definitions may stand in any order where both sides add them (each
/// side's own definitions keep their order, so one may use another); a definition is
/// known by what it binds, so both sides binding one name conflict.
pub(crate) const OCAML: Table<'static> = Table {
    unordered: &[],
    free: &[
        "open_module",
        "value_definition",
        "type_definition",
        "module_definition",
        "module_type_definition",
        "exception_definition",
        "external",
        "class_definition",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["open_module"],
    keys: &[
        ("value_definition", &["@first.pattern"]),
        ("type_definition", &["@first.name"]),
        ("module_definition", &["@first.name"]),
    ],
    separators: &[("compilation_unit", "\n\n")],
    layout_sensitive: false,
};

/// OCaml interfaces: as OCaml.
pub(crate) const OCAML_INTERFACE: Table<'static> = Table {
    unordered: &[],
    free: &[
        "open_module_signature",
        "value_specification",
        "type_definition",
        "module_definition",
        "module_type_definition",
        "exception_definition",
        "external",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["open_module_signature"],
    keys: &[
        ("value_specification", &[":value_name"]),
        ("type_definition", &["@first.name"]),
        ("module_definition", &["@first.name"]),
    ],
    separators: &[("compilation_unit", "\n\n")],
    layout_sensitive: false,
};

/// Elixir: `alias`, `import`, `require` and `use`, which are calls, may stand in any
/// order, and so may functions, known by their names: both sides adding clauses to one
/// function conflict, for the order of clauses matters.
pub(crate) const ELIXIR: Table<'static> = Table {
    unordered: &[],
    free: &[],
    atomic: &[],
    free_by_text: &[(
        "call",
        &[
            "alias *",
            "import *",
            "require *",
            "use *",
            "def *(",
            "def *,",
            "def * do",
            "defp *(",
            "defp *,",
            "defp * do",
            "defmacro *(",
            "defmacro * do",
        ],
    )],
    keyed_by_text: &[],
    keys: &[],
    separators: &[
        ("source", "\n\n"),
        ("do_block", "\n\n"),
        ("arguments", ", "),
    ],
    layout_sensitive: false,
};

/// Lua: function declarations and `local x = require(...)` may stand in any order.
pub(crate) const LUA: Table<'static> = Table {
    unordered: &[],
    free: &["function_declaration"],
    atomic: &[],
    free_by_text: &[("variable_declaration", &["local * = require*"])],
    keyed_by_text: &[],
    keys: &[],
    separators: &[
        ("chunk", "\n\n"),
        ("arguments", ", "),
        ("table_constructor", ", "),
    ],
    layout_sensitive: false,
};

/// Zig: the declarations of a file or a container may stand in any order, and so may
/// tests and fields (not the statements of a function).
pub(crate) const ZIG: Table<'static> = Table {
    unordered: &[],
    free: &[
        "function_declaration",
        "test_declaration",
        "container_field",
        "source_file/variable_declaration",
        "struct_declaration/variable_declaration",
        "enum_declaration/variable_declaration",
        "union_declaration/variable_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[
        ("variable_declaration", &[":identifier"]),
        ("test_declaration", &["@first"]),
    ],
    separators: &[
        ("source_file", "\n\n"),
        ("arguments", ", "),
        ("parameters", ", "),
    ],
    layout_sensitive: false,
};

/// Shell scripts: functions, and `source` or `.` commands, may stand in any order.
pub(crate) const BASH: Table<'static> = Table {
    unordered: &[],
    free: &["function_definition"],
    atomic: &[],
    free_by_text: &[("command", &["source *", ". *"])],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("program", "\n\n")],
    layout_sensitive: false,
};

/// JSON: the members of an object may stand in any order, known by their keys.
pub(crate) const JSON: Table<'static> = Table {
    unordered: &["object"],
    free: &[],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("object", ", "), ("array", ", ")],
    layout_sensitive: false,
};

/// YAML: the pairs of a mapping may stand in any order, known by their keys.
pub(crate) const YAML: Table<'static> = Table {
    unordered: &["block_mapping", "flow_mapping"],
    free: &[],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("flow_mapping", ", "), ("flow_sequence", ", ")],
    // Indentation makes the nesting.
    layout_sensitive: true,
};

/// TOML: the pairs of a table may stand in any order, and so may tables; a pair and a
/// table are known by their keys. Arrays of tables keep their order.
pub(crate) const TOML: Table<'static> = Table {
    unordered: &["table", "inline_table"],
    free: &["table"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[("pair", &["@first"]), ("table", &["@first"])],
    separators: &[
        ("document", "\n\n"),
        ("table", "\n"),
        ("inline_table", ", "),
        ("array", ", "),
    ],
    layout_sensitive: false,
};

/// HTML: the attributes of a tag may stand in any order, known by their names.
pub(crate) const HTML: Table<'static> = Table {
    unordered: &["start_tag", "self_closing_tag"],
    free: &[],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[("attribute", &["@first"])],
    separators: &[("start_tag", " "), ("self_closing_tag", " ")],
    layout_sensitive: false,
};

/// CSS: the declarations of a block may stand in any order, known by their property;
/// rules and imports may stand in any order, a rule known by its selectors.
pub(crate) const CSS: Table<'static> = Table {
    unordered: &["block"],
    free: &[
        "rule_set",
        "import_statement",
        "keyframes_statement",
        "media_statement",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_statement"],
    keys: &[("declaration", &["@first"]), ("rule_set", &["@first"])],
    separators: &[("stylesheet", "\n\n"), ("block", "\n  ")],
    layout_sensitive: false,
};

/// SQL: the columns of a table may stand in any order (statements keep theirs).
pub(crate) const SQL: Table<'static> = Table {
    unordered: &[],
    free: &["column_definition"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("column_definitions", ",\n  ")],
    layout_sensitive: false,
};

/// Markdown: everything keeps its order; a section is known by its heading.
pub(crate) const MARKDOWN: Table<'static> = Table {
    unordered: &[],
    free: &[],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[("section", &["@first"])],
    separators: &[],
    // Indents make code blocks and nested lists; blank lines part blocks.
    layout_sensitive: true,
};

/// Objective-C: as C, with interfaces, implementations, protocols, methods, properties
/// and `@import`s.
pub(crate) const OBJC: Table<'static> = Table {
    unordered: &[],
    free: &[
        "preproc_include",
        "preproc_def",
        "preproc_function_def",
        "module_import",
        "function_definition",
        "type_definition",
        "struct_specifier",
        "enum_specifier",
        "field_declaration",
        "enumerator",
        "class_interface",
        "class_implementation",
        "protocol_declaration",
        "implementation_definition",
        "method_definition",
        "method_declaration",
        "property_declaration",
        "translation_unit/declaration",
        "preproc_if/declaration",
        "preproc_ifdef/declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["preproc_include", "module_import"],
    keys: &[],
    separators: &[("translation_unit", "\n\n")],
    layout_sensitive: false,
};

/// Dart: imports, classes, enums, mixins, extensions, functions and members may stand in
/// any order (a function's signature and body are two elements, which each side adds
/// together).
pub(crate) const DART: Table<'static> = Table {
    unordered: &[],
    free: &[
        "member_declaration",
        "import_or_export",
        "class_declaration",
        "enum_declaration",
        "mixin_declaration",
        "extension_declaration",
        "function_signature",
        "function_body",
        "method_signature",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_or_export"],
    keys: &[],
    separators: &[("source_file", "\n\n"), ("class_body", "\n\n")],
    layout_sensitive: false,
};

/// R: `library`, `require` and `source` calls, and functions assigned to a name, may
/// stand in any order; a function is known by its name.
pub(crate) const R: Table<'static> = Table {
    unordered: &[],
    free: &[],
    atomic: &[],
    free_by_text: &[
        ("call", &["library(*", "require(*", "source(*"]),
        ("binary_operator", &["* <- function", "* = function"]),
    ],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("program", "\n\n"), ("arguments", ", ")],
    layout_sensitive: false,
};

/// Julia: imports, `using`s, functions, structs, macros and modules may stand in any
/// order.
pub(crate) const JULIA: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import_statement",
        "using_statement",
        "function_definition",
        "struct_definition",
        "abstract_definition",
        "macro_definition",
        "module_definition",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_statement", "using_statement"],
    keys: &[],
    separators: &[("source_file", "\n\n")],
    layout_sensitive: false,
};

/// Fortran: programs, modules, subroutines, functions and `use` statements may stand in
/// any order.
pub(crate) const FORTRAN: Table<'static> = Table {
    unordered: &[],
    free: &[
        "program",
        "module",
        "subroutine",
        "function",
        "use_statement",
        "derived_type_definition",
        "interface",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["use_statement"],
    keys: &[],
    separators: &[("translation_unit", "\n\n")],
    layout_sensitive: false,
};

/// MATLAB: functions may stand in any order.
pub(crate) const MATLAB: Table<'static> = Table {
    unordered: &[],
    free: &["function_definition"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("source_file", "\n\n")],
    layout_sensitive: false,
};

/// Groovy (and Gradle scripts): as Java, with functions; the entries of a map may stand
/// in any order.
pub(crate) const GROOVY: Table<'static> = Table {
    unordered: &["map_literal"],
    free: &[
        "import_declaration",
        "class_declaration",
        "interface_declaration",
        "enum_declaration",
        "method_declaration",
        "function_definition",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_declaration"],
    keys: &[],
    separators: &[("program", "\n\n"), ("class_body", "\n\n")],
    layout_sensitive: false,
};

/// PowerShell: functions, classes and their methods may stand in any order, and so may
/// `Import-Module` and dot-sourcing commands.
pub(crate) const POWERSHELL: Table<'static> = Table {
    unordered: &[],
    free: &[
        "function_statement",
        "class_statement",
        "class_method_definition",
        "enum_statement",
    ],
    atomic: &[],
    free_by_text: &[("pipeline", &["Import-Module *", ". *"])],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("statement_list", "\n\n")],
    layout_sensitive: false,
};

/// Erlang: functions, records, types, includes and attributes may stand in any order.
pub(crate) const ERLANG: Table<'static> = Table {
    unordered: &[],
    free: &[
        "fun_decl",
        "record_decl",
        "type_alias",
        "pp_include",
        "pp_include_lib",
        "pp_define",
        "export_attribute",
        "import_attribute",
        "behaviour_attribute",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[
        "pp_include",
        "pp_include_lib",
        "export_attribute",
        "import_attribute",
        "behaviour_attribute",
    ],
    keys: &[],
    separators: &[("source_file", "\n\n")],
    layout_sensitive: false,
};

/// F#: `open`s, types, modules and definitions may stand in any order where both sides
/// add them; a definition is known by its name, so both sides binding one name conflict.
pub(crate) const FSHARP: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import_decl",
        "type_definition",
        "module_defn",
        "exception_definition",
        "file/declaration_expression",
        "named_module/declaration_expression",
        "namespace/declaration_expression",
        "module_defn/declaration_expression",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_decl"],
    keys: &[("declaration_expression", &["@first.@first.@first"])],
    separators: &[],
    // The light syntax: indentation makes the blocks.
    layout_sensitive: true,
};

/// F# signatures: `open`s, types and modules may stand in any order.
pub(crate) const FSHARP_SIGNATURE: Table<'static> = Table {
    unordered: &[],
    free: &["import_decl", "type_definition", "module_defn"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_decl"],
    keys: &[],
    separators: &[],
    // The light syntax: indentation makes the blocks.
    layout_sensitive: true,
};

/// Elm: imports, values, types and annotations may stand in any order; a value is known
/// by its name.
pub(crate) const ELM: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import_clause",
        "value_declaration",
        "type_declaration",
        "type_alias_declaration",
        "type_annotation",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_clause"],
    keys: &[("value_declaration", &[":function_declaration_left.@first"])],
    separators: &[("file", "\n\n\n")],
    // The layout rule: indentation makes the blocks.
    layout_sensitive: true,
};

/// Gleam: imports, functions, types and constants may stand in any order.
pub(crate) const GLEAM: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import",
        "function",
        "type_definition",
        "type_alias",
        "constant",
        "external_function",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import"],
    keys: &[],
    separators: &[("source_file", "\n\n")],
    layout_sensitive: false,
};

/// Solidity: imports, contracts, interfaces, libraries, functions, modifiers, events,
/// errors, structs and enums may stand in any order (state variables keep theirs: they
/// lay out storage).
pub(crate) const SOLIDITY: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import_directive",
        "contract_declaration",
        "interface_declaration",
        "library_declaration",
        "function_definition",
        "modifier_definition",
        "event_definition",
        "error_declaration",
        "struct_declaration",
        "enum_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_directive"],
    keys: &[],
    separators: &[("source_file", "\n\n"), ("contract_body", "\n\n")],
    layout_sensitive: false,
};

/// Nix: the bindings of an attribute set or a `let` may stand in any order, known by
/// their attribute paths.
pub(crate) const NIX: Table<'static> = Table {
    unordered: &["binding_set"],
    free: &[],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[("binding", &["attrpath"])],
    separators: &[],
    layout_sensitive: false,
};

/// HCL (Terraform): the blocks and attributes of a body may stand in any order, an
/// attribute known by its name; so may the elements of an object.
pub(crate) const HCL: Table<'static> = Table {
    unordered: &["body", "object"],
    free: &[],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[("attribute", &["@first"])],
    separators: &[("body", "\n\n")],
    layout_sensitive: false,
};

/// Protocol Buffers: imports, options, messages, enums and services may stand in any
/// order, and so may the fields of a message, the values of an enum and the calls of a
/// service. A field is known by its number: both sides adding a field with one number
/// conflict.
pub(crate) const PROTO: Table<'static> = Table {
    unordered: &["message_body", "enum_body", "service"],
    free: &["import", "option", "message", "enum", "service"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import", "option"],
    keys: &[
        ("message", &[":message_name"]),
        ("enum", &[":enum_name"]),
        ("service", &[":service_name"]),
        ("field", &[":field_number"]),
        ("enum_field", &[":int_lit"]),
    ],
    separators: &[("source_file", "\n\n"), ("message_body", "\n  ")],
    layout_sensitive: false,
};

/// Makefiles: rules and includes may stand in any order (the first rule stays first: it
/// is not added); a rule is known by its targets.
pub(crate) const MAKE: Table<'static> = Table {
    unordered: &[],
    free: &["rule", "include_directive"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["include_directive"],
    keys: &[("rule", &["@first"])],
    separators: &[("makefile", "\n\n")],
    // A recipe line starts with a tab.
    layout_sensitive: true,
};

/// `CMake`: functions, macros, and the `include`, `find_package` and `add_subdirectory`
/// commands may stand in any order.
pub(crate) const CMAKE: Table<'static> = Table {
    unordered: &[],
    free: &["function_def", "macro_def"],
    atomic: &[],
    free_by_text: &[(
        "normal_command",
        &["include(*", "find_package(*", "add_subdirectory(*"],
    )],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("source_file", "\n")],
    layout_sensitive: false,
};

/// Starlark (Bazel): the statements at the top of a file (rules, `load`s) and functions
/// may stand in any order; the keys of a dictionary too.
pub(crate) const STARLARK: Table<'static> = Table {
    unordered: &["dictionary"],
    free: &["function_definition", "module/expression_statement"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[],
    separators: &[
        ("module", "\n\n"),
        ("dictionary", ", "),
        ("argument_list", ", "),
    ],
    // Indentation makes the blocks, as in Python.
    layout_sensitive: true,
};

/// XML: the attributes of a tag may stand in any order, known by their names.
pub(crate) const XML: Table<'static> = Table {
    unordered: &["STag", "EmptyElemTag"],
    free: &[],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[("Attribute", &["@first"])],
    separators: &[("STag", " "), ("EmptyElemTag", " ")],
    layout_sensitive: false,
};

/// GraphQL: definitions may stand in any order, and so may the fields of a type, the
/// values of an enum and the fields of an input; each known by its name.
pub(crate) const GRAPHQL: Table<'static> = Table {
    unordered: &[
        "fields_definition",
        "enum_values_definition",
        "input_fields_definition",
    ],
    free: &["definition"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[
        ("field_definition", &[":name"]),
        ("input_value_definition", &[":name"]),
        ("object_type_definition", &[":name"]),
        ("interface_type_definition", &[":name"]),
        ("input_object_type_definition", &[":name"]),
        ("enum_type_definition", &[":name"]),
    ],
    separators: &[("source_file", "\n\n")],
    layout_sensitive: false,
};

/// INI: sections may stand in any order, and so may the settings of a section; each
/// known by its name.
pub(crate) const INI: Table<'static> = Table {
    unordered: &["section"],
    free: &["section"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[("section", &["@first"]), ("setting", &["@first"])],
    separators: &[("document", "\n\n"), ("section", "\n")],
    // An indented line continues the value above it, as Python's configuration parser reads it.
    layout_sensitive: true,
};

/// Verilog and `SystemVerilog`: modules, packages, interfaces, classes, includes and
/// package imports may stand in any order.
pub(crate) const VERILOG: Table<'static> = Table {
    unordered: &[],
    free: &[
        "module_declaration",
        "package_declaration",
        "interface_declaration",
        "class_declaration",
        "include_compiler_directive",
        "package_import_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["include_compiler_directive", "package_import_declaration"],
    keys: &[],
    separators: &[("source_file", "\n\n")],
    layout_sensitive: false,
};

/// VHDL: design units, `use` and `library` clauses, entities, architectures and packages
/// may stand in any order.
pub(crate) const VHDL: Table<'static> = Table {
    unordered: &[],
    free: &[
        "design_unit",
        "use_clause",
        "library_clause",
        "entity_declaration",
        "architecture_definition",
        "package_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["use_clause", "library_clause"],
    keys: &[],
    separators: &[("design_file", "\n\n")],
    layout_sensitive: false,
};

/// Scheme: definitions and imports may stand in any order, a definition known by its name.
pub(crate) const SCHEME: Table<'static> = Table {
    unordered: &[],
    free: &[],
    atomic: &[],
    free_by_text: &[(
        "list",
        &["(define * ", "(define *", "(import *", "(define-syntax * "],
    )],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("program", "\n\n")],
    layout_sensitive: false,
};

/// Racket: definitions, `require`s and `provide`s may stand in any order, a definition
/// known by its name.
pub(crate) const RACKET: Table<'static> = Table {
    unordered: &[],
    free: &[],
    atomic: &[],
    free_by_text: &[(
        "list",
        &[
            "(define * ",
            "(define *",
            "(require *",
            "(provide *",
            "(define-syntax * ",
        ],
    )],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("program", "\n\n")],
    layout_sensitive: false,
};

/// Common Lisp: functions, macros, variables, classes and methods may stand in any order,
/// each known by its name.
pub(crate) const COMMONLISP: Table<'static> = Table {
    unordered: &[],
    free: &[],
    atomic: &[],
    free_by_text: &[(
        "list_lit",
        &[
            "(defun * ",
            "(defmacro * ",
            "(defmethod * ",
            "(defvar * ",
            "(defvar *",
            "(defparameter * ",
            "(defconstant * ",
            "(defclass * ",
            "(defgeneric * ",
            "(defstruct * ",
            "(defpackage *",
            "(in-package *",
        ],
    )],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("source", "\n\n")],
    layout_sensitive: false,
};

/// D: imports, functions, classes, structs, enums and interfaces may stand in any order.
pub(crate) const D: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import_declaration",
        "function_declaration",
        "class_declaration",
        "struct_declaration",
        "enum_declaration",
        "interface_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_declaration"],
    keys: &[],
    separators: &[("source_file", "\n\n")],
    layout_sensitive: false,
};

/// Pascal: procedures and functions may stand in any order, and so may the units a
/// `uses` clause names.
pub(crate) const PASCAL: Table<'static> = Table {
    unordered: &["declUses"],
    free: &["defProc"],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &[],
    keys: &[],
    separators: &[],
    layout_sensitive: false,
};

/// Odin: imports and the declarations of a file may stand in any order.
pub(crate) const ODIN: Table<'static> = Table {
    unordered: &[],
    free: &[
        "import_declaration",
        "procedure_declaration",
        "overloaded_procedure_declaration",
        "struct_declaration",
        "enum_declaration",
        "union_declaration",
        "bit_field_declaration",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_declaration"],
    keys: &[],
    separators: &[("source_file", "\n\n")],
    layout_sensitive: false,
};

/// Typst: imports may stand in any order (the text keeps its own).
pub(crate) const TYPST: Table<'static> = Table {
    unordered: &[],
    free: &[],
    atomic: &[],
    free_by_text: &[("code", &["#import *", "#include *"])],
    keyed_by_text: &[],
    keys: &[],
    separators: &[],
    // Indentation nests the items of lists.
    layout_sensitive: true,
};

/// SCSS: as CSS, with `@use`, `@forward`, mixins and functions.
pub(crate) const SCSS: Table<'static> = Table {
    unordered: &["block"],
    free: &[
        "rule_set",
        "import_statement",
        "use_statement",
        "forward_statement",
        "mixin_statement",
        "function_statement",
        "keyframes_statement",
        "media_statement",
    ],
    atomic: &[],
    free_by_text: &[],
    keyed_by_text: &["import_statement", "use_statement", "forward_statement"],
    keys: &[("declaration", &["@first"]), ("rule_set", &["@first"])],
    separators: &[("stylesheet", "\n\n"), ("block", "\n  ")],
    layout_sensitive: false,
};

/// Fish: functions and `source` commands may stand in any order.
pub(crate) const FISH: Table<'static> = Table {
    unordered: &[],
    free: &["function_definition"],
    atomic: &[],
    free_by_text: &[("command", &["source *"])],
    keyed_by_text: &[],
    keys: &[],
    separators: &[("program", "\n\n")],
    layout_sensitive: false,
};
