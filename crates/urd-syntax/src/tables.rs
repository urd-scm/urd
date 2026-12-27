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
};
