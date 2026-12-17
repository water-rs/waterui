//! Fixture crate emitting `.wmeta` TypeScript mount, props schema, catalog,
//! and runtime fingerprint metadata records for `ts_declarations` tests.
//!
//! Built with `--crate-type rlib` under the `dev` profile (`debug_assertions`
//! enabled), matching how `waterui-cli` inspects user and dependency `.rlib`s.
//! Role features (`role_app`, `role_ts`, `role_internal`) allow splitting the
//! emitted metadata across three separate `.rlib` artifacts just like a real
//! WaterUI build (`user crate`, `waterui-ts`, `waterui-internal`).

#[allow(unused_imports)]
use waterui_ts_schema::{
    CatalogSchema, ChildrenSlot, ComponentSchema, EnumRepresentation, EnumSchema, FieldSchema,
    ModifierSchema, NumberKind, RuntimePart, StructSchema, TypeSchema, VariantPayload,
    VariantSchema, contract_hash, encode, encode_catalog, encode_mount, encode_runtime_half,
    payload,
};

macro_rules! wmeta_record {
    ($static_name:ident, $record_name:expr, $payload_expr:expr) => {
        const _: () = {
            const NAME: &[u8] = $record_name.as_bytes();
            const DATA: &[u8] = $payload_expr;
            #[cfg(debug_assertions)]
            #[used]
            #[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".wmeta"))]
            #[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,__wmeta"))]
            #[allow(non_upper_case_globals)]
            static $static_name: [u8; NAME.len() + DATA.len() + 2] =
                waterui_meta::dir_entry(NAME, DATA);
        };
    };
}

// ---- App crate records (`waterui_meta_tsx_*` + app-defined props) ----

#[cfg(feature = "role_app")]
const BADGE_SCHEMA: StructSchema = StructSchema::new(
    "Badge",
    &[
        FieldSchema::new("label", TypeSchema::String),
        FieldSchema::new("count", TypeSchema::Number(NumberKind::U32)),
    ],
);

#[cfg(feature = "role_app")]
const TIER_SCHEMA: EnumSchema = EnumSchema::new(
    "Tier",
    EnumRepresentation::Tagged {
        tag: "kind",
        content: "value",
    },
    &[
        VariantSchema::new("Free", VariantPayload::Unit),
        VariantSchema::new(
            "Pro",
            VariantPayload::Struct(&[FieldSchema::new(
                "seats",
                TypeSchema::Number(NumberKind::U32),
            )]),
        ),
    ],
);

#[cfg(all(feature = "role_app", not(feature = "extra_field")))]
const PROMO_FIELDS: &[FieldSchema] = &[
    FieldSchema::new("badge", TypeSchema::Struct(BADGE_SCHEMA)),
    FieldSchema::new("tier", TypeSchema::Enum(TIER_SCHEMA)),
    FieldSchema::new("title", TypeSchema::Accessor(&TypeSchema::String)),
    FieldSchema::new("enabled", TypeSchema::Signal(&TypeSchema::Bool)),
    FieldSchema::new(
        "onSelect",
        TypeSchema::Callback(&[TypeSchema::Enum(TIER_SCHEMA)]),
    ),
];

#[cfg(all(feature = "role_app", feature = "extra_field"))]
const PROMO_FIELDS: &[FieldSchema] = &[
    FieldSchema::new("badge", TypeSchema::Struct(BADGE_SCHEMA)),
    FieldSchema::new("tier", TypeSchema::Enum(TIER_SCHEMA)),
    FieldSchema::new("title", TypeSchema::Accessor(&TypeSchema::String)),
    FieldSchema::new("enabled", TypeSchema::Signal(&TypeSchema::Bool)),
    FieldSchema::new(
        "onSelect",
        TypeSchema::Callback(&[TypeSchema::Enum(TIER_SCHEMA)]),
    ),
    FieldSchema::new("subtitle", TypeSchema::Option(&TypeSchema::String)),
];

#[cfg(feature = "role_app")]
const PROMO_SCHEMA: TypeSchema = TypeSchema::Struct(StructSchema::new("PromoProps", PROMO_FIELDS));

#[cfg(feature = "role_app")]
const PROMO_BYTES: [u8; waterui_ts_schema::encoded_len(&PROMO_SCHEMA) + 1] = encode(&PROMO_SCHEMA);
#[cfg(feature = "role_app")]
wmeta_record!(
    waterui_meta_tsprops_promo_props,
    "waterui_meta_tsprops_promo_props",
    payload(&PROMO_BYTES)
);

const NO_PROPS_SCHEMA_DEF: TypeSchema = TypeSchema::Struct(StructSchema::new("NoProps", &[]));
const NO_PROPS_BYTES_DEF: [u8; waterui_ts_schema::encoded_len(&NO_PROPS_SCHEMA_DEF) + 1] =
    encode(&NO_PROPS_SCHEMA_DEF);

// Mounts deliberately emitted in reverse lexicographical order to verify
// deterministic canonical sorting in manifests and generated files.
#[cfg(feature = "role_app")]
const MOUNT_PROMO_BYTES: [u8; waterui_ts_schema::mount_encoded_len(
    "src/views/promo.tsx",
    "PromoProps",
    contract_hash(payload(&PROMO_BYTES)),
) + 1] = encode_mount(
    "src/views/promo.tsx",
    "PromoProps",
    contract_hash(payload(&PROMO_BYTES)),
);
#[cfg(feature = "role_app")]
wmeta_record!(
    waterui_meta_tsx_promo,
    "waterui_meta_tsx_promo",
    payload(&MOUNT_PROMO_BYTES)
);

#[cfg(feature = "role_app")]
const MOUNT_ABOUT_BYTES: [u8; waterui_ts_schema::mount_encoded_len(
    "src/views/about.tsx",
    "NoProps",
    contract_hash(payload(&NO_PROPS_BYTES_DEF)),
) + 1] = encode_mount(
    "src/views/about.tsx",
    "NoProps",
    contract_hash(payload(&NO_PROPS_BYTES_DEF)),
);
#[cfg(feature = "role_app")]
wmeta_record!(
    waterui_meta_tsx_about,
    "waterui_meta_tsx_about",
    payload(&MOUNT_ABOUT_BYTES)
);

// ---- `waterui-ts` dependency rlib records (`NoProps` + runtime library half) ----

#[cfg(feature = "role_ts")]
wmeta_record!(
    waterui_meta_tsprops_no_props,
    "waterui_meta_tsprops_no_props",
    payload(&NO_PROPS_BYTES_DEF)
);

#[cfg(feature = "role_ts")]
const LIB_HALF_BYTES: [u8; waterui_ts_schema::runtime_half_encoded_len(
    RuntimePart::Library,
    0x1111_2222_3333_4444,
) + 1] = encode_runtime_half(RuntimePart::Library, 0x1111_2222_3333_4444);
#[cfg(feature = "role_ts")]
wmeta_record!(
    waterui_meta_ts_runtime_library,
    "waterui_meta_ts_runtime_library",
    payload(&LIB_HALF_BYTES)
);

// ---- `waterui-internal` dependency rlib records (`ts_catalog` + runtime catalog half) ----

#[cfg(feature = "role_internal")]
const PADDING_TYPE: TypeSchema =
    TypeSchema::Union(&[TypeSchema::Bool, TypeSchema::Number(NumberKind::F64)]);
#[cfg(feature = "role_internal")]
const MODIFIERS: [ModifierSchema; 1] = [ModifierSchema::new(
    "padding",
    "Insets around the view.",
    &PADDING_TYPE,
)];
#[cfg(feature = "role_internal")]
const VSTACK_ATTRS: StructSchema = StructSchema::new(
    "VStackAttributes",
    &[FieldSchema::new(
        "spacing",
        TypeSchema::Option(&TypeSchema::Accessor(&TypeSchema::Number(NumberKind::F32))),
    )],
);
#[cfg(feature = "role_internal")]
const TEXT_ATTRS: StructSchema = StructSchema::new(
    "TextAttributes",
    &[FieldSchema::new(
        "content",
        TypeSchema::Accessor(&TypeSchema::String),
    )],
);
#[cfg(feature = "role_internal")]
const COMPONENTS: [ComponentSchema; 2] = [
    ComponentSchema::new(
        "VStack",
        "Stacks its children top to bottom.",
        VSTACK_ATTRS,
        ChildrenSlot::Content,
    ),
    ComponentSchema::new(
        "Text",
        "Displays styled text.",
        TEXT_ATTRS,
        ChildrenSlot::None,
    ),
];
#[cfg(feature = "role_internal")]
const CATALOG_SCHEMA: CatalogSchema = CatalogSchema::new(&COMPONENTS, &MODIFIERS);
#[cfg(feature = "role_internal")]
const CATALOG_BYTES: [u8; waterui_ts_schema::catalog_encoded_len(&CATALOG_SCHEMA) + 1] =
    encode_catalog(&CATALOG_SCHEMA);
#[cfg(feature = "role_internal")]
wmeta_record!(
    waterui_meta_ts_catalog,
    "waterui_meta_ts_catalog",
    payload(&CATALOG_BYTES)
);

#[cfg(feature = "role_internal")]
const CATALOG_HALF_BYTES: [u8; waterui_ts_schema::runtime_half_encoded_len(
    RuntimePart::Catalog,
    0x5555_6666_7777_8888,
) + 1] = encode_runtime_half(RuntimePart::Catalog, 0x5555_6666_7777_8888);
#[cfg(feature = "role_internal")]
wmeta_record!(
    waterui_meta_ts_runtime_catalog,
    "waterui_meta_ts_runtime_catalog",
    payload(&CATALOG_HALF_BYTES)
);
