//! The [`TypeLoader`] trait and associated tools.
//!
//! When deserializing from OPC UA formats, extension objects can contain
//! a large variety of structures, including custom ones defined by extensions to the standard.
//!
//! In order to work with these, each set of types implements [`TypeLoader`], and a list
//! of type loaders are passed along during decoding.

mod fallback;

pub use fallback::{ByteStringBody, FallbackTypeLoader, JsonBody, XmlBody};

use std::{io::Read, sync::Arc};

use chrono::TimeDelta;
use hashbrown::HashMap;
use ng_gateway_runtime::admission::ByteBudget;

use crate::custom::{DataTypeTree, DynamicTypeLoader};
use crate::extension_object::ExtensionObject;
use crate::namespaces::mapper::UninitializedIndex;
use crate::namespaces::NamespaceMap;
use crate::{
    admission::DecodeScope, DecodingOptions, EncodingResult, Error, GeneratedTypeLoader, NodeId,
};

type BinaryLoadFun = fn(&mut dyn Read, &Context<'_>) -> EncodingResult<ExtensionObject>;

#[cfg(feature = "xml")]
type XmlLoadFun = fn(
    &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
    &Context<'_>,
) -> EncodingResult<ExtensionObject>;

#[cfg(feature = "json")]
type JsonLoadFun = fn(
    &mut crate::json::JsonStreamReader<&mut dyn std::io::Read>,
    &Context<'_>,
) -> EncodingResult<ExtensionObject>;

#[derive(Default)]
/// Type used by generated type loaders to store deserialization functions.
pub struct TypeLoaderInstance {
    binary_types: HashMap<u32, BinaryLoadFun>,

    #[cfg(feature = "xml")]
    xml_types: HashMap<u32, XmlLoadFun>,

    #[cfg(feature = "json")]
    json_types: HashMap<u32, JsonLoadFun>,
}

impl TypeLoaderInstance {
    /// Create a new empty type loader instance.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a binary type decoding function.
    pub fn add_binary_type(&mut self, data_type: u32, encoding_type: u32, fun: BinaryLoadFun) {
        self.binary_types.insert(data_type, fun);
        self.binary_types.insert(encoding_type, fun);
    }

    #[cfg(feature = "xml")]
    /// Add an XML type decoding function.
    pub fn add_xml_type(&mut self, data_type: u32, encoding_type: u32, fun: XmlLoadFun) {
        self.xml_types.insert(data_type, fun);
        self.xml_types.insert(encoding_type, fun);
    }

    #[cfg(feature = "json")]
    /// Add a JSON type decoding function.
    pub fn add_json_type(&mut self, data_type: u32, encoding_type: u32, fun: JsonLoadFun) {
        self.json_types.insert(data_type, fun);
        self.json_types.insert(encoding_type, fun);
    }

    /// Decode the type with ID `ty` using binary encoding.
    pub fn decode_binary(
        &self,
        ty: u32,
        stream: &mut dyn Read,
        context: &Context<'_>,
    ) -> Option<EncodingResult<ExtensionObject>> {
        let fun = self.binary_types.get(&ty)?;
        Some(fun(stream, context))
    }

    #[cfg(feature = "xml")]
    /// Decode the type with ID `ty` from a NodeSet2 XML node.
    pub fn decode_xml(
        &self,
        ty: u32,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        context: &Context<'_>,
    ) -> Option<EncodingResult<ExtensionObject>> {
        let fun = self.xml_types.get(&ty)?;
        Some(fun(stream, context))
    }

    #[cfg(feature = "json")]
    /// Decode the type with ID `ty` using JSON encoding.
    pub fn decode_json(
        &self,
        ty: u32,
        stream: &mut crate::json::JsonStreamReader<&mut dyn std::io::Read>,
        context: &Context<'_>,
    ) -> Option<EncodingResult<ExtensionObject>> {
        let fun = self.json_types.get(&ty)?;
        Some(fun(stream, context))
    }
}

/// Convenience trait for a type loader using a static [`TypeLoaderInstance`] and
/// namespace known at compile time.
///
/// Types implementing this blanket implement [`TypeLoader`]
pub trait StaticTypeLoader {
    /// Get the type loader instance used by this type loader.
    fn instance() -> &'static TypeLoaderInstance;

    /// Get the namespace this type loader manages.
    fn namespace() -> &'static str;
}

impl<T> TypeLoader for T
where
    T: StaticTypeLoader + Send + Sync + 'static,
{
    #[cfg(feature = "xml")]
    fn load_from_xml(
        &self,
        node_id: &crate::NodeId,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
        _name: &str,
    ) -> Option<crate::EncodingResult<ExtensionObject>> {
        let idx = ctx.namespaces().get_index(Self::namespace())?;
        if idx != node_id.namespace {
            return None;
        }
        let Some(num_id) = node_id.as_u32() else {
            return Some(Err(Error::decoding(
                "Unsupported encoding ID. Only numeric encoding IDs are currently supported",
            )));
        };
        Self::instance().decode_xml(num_id, stream, ctx)
    }

    #[cfg(feature = "json")]
    fn load_from_json(
        &self,
        node_id: &crate::NodeId,
        stream: &mut crate::json::JsonStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
    ) -> Option<crate::EncodingResult<ExtensionObject>> {
        let idx = ctx.namespaces().get_index(Self::namespace())?;
        if idx != node_id.namespace {
            return None;
        }
        let Some(num_id) = node_id.as_u32() else {
            return Some(Err(Error::decoding(
                "Unsupported encoding ID. Only numeric encoding IDs are currently supported",
            )));
        };
        Self::instance().decode_json(num_id, stream, ctx)
    }

    fn load_from_binary(
        &self,
        node_id: &NodeId,
        stream: &mut dyn Read,
        ctx: &Context<'_>,
        _length: Option<usize>,
    ) -> Option<crate::EncodingResult<ExtensionObject>> {
        let idx = ctx.namespaces().get_index(Self::namespace())?;
        if idx != node_id.namespace {
            return None;
        }
        let Some(num_id) = node_id.as_u32() else {
            return Some(Err(Error::decoding(
                "Unsupported encoding ID. Only numeric encoding IDs are currently supported",
            )));
        };
        Self::instance().decode_binary(num_id, stream, ctx)
    }

    fn priority(&self) -> TypeLoaderPriority {
        TypeLoaderPriority::Generated
    }
}

/// Owned variant of [Context], this is stored by clients and servers, which
/// call the [ContextOwned::context] method to produce a [Context]
/// for decoding/encoding. Construct it with explicit namespace ownership;
/// no infallible Default may silently create an independent budget root.
pub struct ContextOwned {
    namespaces: NamespaceMap,
    loaders: TypeLoaderCollection,
    options: DecodingOptions<'static>,
}

impl std::fmt::Debug for ContextOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextOwned")
            .field("namespaces", &self.namespaces)
            .field("options", &self.options)
            .finish()
    }
}

impl ContextOwned {
    /// Finite standalone decoder capacity; applications can supply their aggregate domain.
    pub const DEFAULT_ALLOCATION_BYTES: usize = 64 * 1024 * 1024;

    /// Borrow the original domain without creating a per-response replacement pool.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.namespaces.allocation_budget()
    }

    /// Create a new context.
    pub fn new(
        namespaces: NamespaceMap,
        loaders: TypeLoaderCollection,
        options: DecodingOptions<'static>,
    ) -> Self {
        Self {
            namespaces,
            loaders,
            options,
        }
    }

    /// Create a new context, including the core type loader.
    pub fn new_default(namespaces: NamespaceMap, options: DecodingOptions<'static>) -> Self {
        Self::new(namespaces, TypeLoaderCollection::new(), options)
    }

    /// Freeze namespace meaning and provider order for an asynchronous response in this domain.
    /// New snapshot metadata is admitted before copying; URI/model observers keep original owners.
    pub fn snapshot(&self) -> EncodingResult<crate::admission::shared::SharedDecoded<Self>> {
        crate::admission::shared::SharedDecoded::build(
            DecodeScope::new(self.allocation_budget()),
            |scope| {
                let mut loaders =
                    scope.vector::<Arc<dyn TypeLoader>>(self.loaders.loaders.len())?;
                loaders.extend(self.loaders.loaders.iter().map(Arc::clone));
                Ok(Self {
                    namespaces: self.namespaces.clone(),
                    loaders: TypeLoaderCollection {
                        loaders,
                        dynamic: self.loaders.dynamic.clone(),
                    },
                    options: self.options.clone(),
                })
            },
        )
    }

    /// Return a context for decoding.
    pub fn context(&self) -> Context<'_> {
        Context {
            namespaces: &self.namespaces,
            loaders: &self.loaders,
            options: self.options.clone(),
            aliases: None,
            index_map: None,
        }
    }

    /// Get the namespace map.
    pub fn namespaces(&self) -> &NamespaceMap {
        &self.namespaces
    }

    /// Publish a pre-admitted snapshot only within this context's original domain.
    pub fn set_namespaces(&mut self, namespaces: NamespaceMap) -> EncodingResult<()> {
        if !namespaces.is_admitted_by(self.allocation_budget()) {
            return Err(Error::new(
                crate::StatusCode::BadInvalidArgument,
                "namespace snapshot belongs to another allocation domain",
            ));
        }
        let preserves_meaning = namespaces.preserves_indices_of(&self.namespaces);
        self.namespaces = namespaces;
        if !preserves_meaning {
            self.clear_dynamic_types();
        }
        Ok(())
    }

    /// Get the decoding options.
    pub fn options(&self) -> &DecodingOptions<'static> {
        &self.options
    }

    /// Get the decoding options mutably.
    pub fn options_mut(&mut self) -> &mut DecodingOptions<'static> {
        &mut self.options
    }

    /// Replace the session's acquired schema without growing the provider registry.
    pub fn set_dynamic_types(&mut self, tree: DataTypeTree) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            self.allocation_budget(),
            tree.allocation_budget(),
        ) {
            return Err(Error::new(
                crate::StatusCode::BadInvalidArgument,
                "Dynamic schema belongs to another domain",
            ));
        }
        self.loaders.dynamic = Some(DynamicTypeLoader::new(tree));
        Ok(())
    }

    /// A replacement server session cannot inherit the previous session's acquired schema.
    pub fn clear_dynamic_types(&mut self) {
        self.loaders.dynamic = None;
    }

    /// Get a mutable reference to the type loaders.
    pub fn loaders_mut(&mut self) -> &mut TypeLoaderCollection {
        &mut self.loaders
    }
}

#[derive(Clone)]
/// Wrapper type around a vector of type loaders that maintains
/// sorted order according to the `priority` of each type loader.
pub struct TypeLoaderCollection {
    loaders: Vec<Arc<dyn TypeLoader>>,
    /// One acquired model replaces its predecessor; static application providers remain separate.
    dynamic: Option<DynamicTypeLoader>,
}

impl Default for TypeLoaderCollection {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeLoaderCollection {
    /// Create a new type loader collection containing only the
    /// generated type loader and the fallback type loader.
    pub fn new() -> Self {
        Self {
            loaders: vec![Arc::new(GeneratedTypeLoader), Arc::new(FallbackTypeLoader)],
            dynamic: None,
        }
    }

    /// Create a new type loader collection without any type loaders at all,
    /// not even the built-ins. This is usually only useful for testing.
    pub fn new_empty() -> Self {
        Self {
            loaders: Vec::new(),
            dynamic: None,
        }
    }

    /// Add a type loader to the collection.
    pub fn add_type_loader(&mut self, loader: impl TypeLoader + 'static) {
        self.add(Arc::new(loader));
    }

    /// Add a type loader to the collection.
    pub fn add(&mut self, loader: Arc<dyn TypeLoader>) {
        let priority = loader.priority();
        for i in 0..self.loaders.len() {
            if self.loaders[i].priority() > priority {
                self.loaders.insert(i, loader);
                return;
            }
        }
        self.loaders.push(loader);
    }

    /// Iterate over the type loaders.
    pub fn iter(&self) -> <&Self as IntoIterator>::IntoIter {
        self.into_iter()
    }
}

/// Borrow sorted providers without exposing their raw shared pointers.
pub struct TypeLoaderIter<'a> {
    /// Existing application providers, already sorted by priority.
    regular: std::slice::Iter<'a, Arc<dyn TypeLoader>>,
    /// At most one session-acquired immutable model.
    dynamic: Option<&'a DynamicTypeLoader>,
}
impl<'a> Iterator for TypeLoaderIter<'a> {
    type Item = &'a dyn TypeLoader;
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(dynamic) = self.dynamic {
            if self
                .regular
                .as_slice()
                .first()
                .is_none_or(|provider| provider.priority() > dynamic.priority())
            {
                self.dynamic = None;
                return Some(dynamic);
            }
        }
        self.regular.next().map(Arc::as_ref)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let count = self.regular.len() + usize::from(self.dynamic.is_some());
        (count, Some(count))
    }
}
impl ExactSizeIterator for TypeLoaderIter<'_> {}
impl<'a> IntoIterator for &'a TypeLoaderCollection {
    type Item = &'a dyn TypeLoader;
    type IntoIter = TypeLoaderIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        TypeLoaderIter {
            regular: self.loaders.iter(),
            dynamic: self.dynamic.as_ref(),
        }
    }
}

/// Decoding/encoding context. Lifetime is typically tied to an instance of [ContextOwned].
pub struct Context<'a> {
    namespaces: &'a NamespaceMap,
    loaders: &'a TypeLoaderCollection,
    options: DecodingOptions<'a>,
    aliases: Option<&'a HashMap<String, String>>,
    index_map: Option<&'a [(u16, u16)]>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
/// Priority of the given type loader.
/// Type loaders should be sorted by this value, to ensure that
/// correct implementations are selected if multiple type loaders
/// handle the same type.
pub enum TypeLoaderPriority {
    /// Reserved for the core namespace.
    Core,
    /// Any generated type loader.
    Generated,
    /// Some form of dynamic type loader, can specify a custom
    /// priority greater than 1.
    Dynamic(u32),
    /// Fallback, will always be sorted last.
    Fallback,
}

impl TypeLoaderPriority {
    /// Get the priority of the type loader as a number.
    pub fn priority(&self) -> u32 {
        match self {
            Self::Core => 0,
            Self::Generated => 1,
            Self::Dynamic(v) => *v,
            Self::Fallback => u32::MAX,
        }
    }
}

impl PartialOrd for TypeLoaderPriority {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TypeLoaderPriority {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.priority().cmp(&other.priority())
    }
}

/// Trait for a collection of types.
/// Each method in this trait should try to decode the passed stream/body
/// into an admitted [ExtensionObject], and return `None` if the `node_id` does not match
/// any variant. It should only return an error if the `node_id` is a match,
/// but decoding failed.
pub trait TypeLoader: Send + Sync {
    #[cfg(feature = "xml")]
    /// Load the type given by `node_id` from XML by trying each
    /// registered type loader until one returns `Some`.
    fn load_from_xml(
        &self,
        node_id: &crate::NodeId,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
        name: &str,
    ) -> Option<crate::EncodingResult<ExtensionObject>>;

    #[cfg(feature = "json")]
    /// Load the type given by `node_id` from JSON by trying each
    /// registered type loader until one returns `Some`.
    fn load_from_json(
        &self,
        node_id: &crate::NodeId,
        stream: &mut crate::json::JsonStreamReader<&mut dyn std::io::Read>,
        ctx: &Context<'_>,
    ) -> Option<crate::EncodingResult<ExtensionObject>>;

    /// Load the type given by `node_id` from Binary by trying each
    /// registered type loader until one returns `Some`.
    fn load_from_binary(
        &self,
        node_id: &NodeId,
        stream: &mut dyn Read,
        ctx: &Context<'_>,
        length: Option<usize>,
    ) -> Option<crate::EncodingResult<ExtensionObject>>;

    /// Get the priority of this type loader.
    fn priority(&self) -> TypeLoaderPriority {
        TypeLoaderPriority::Generated
    }
}

impl<'source: 'view, 'view> From<&'view Context<'source>> for Context<'view> {
    fn from(context: &'view Context<'source>) -> Self {
        Self {
            namespaces: context.namespaces,
            loaders: context.loaders,
            options: DecodingOptions::from(&context.options),
            aliases: context.aliases,
            index_map: context.index_map,
        }
    }
}

impl<'a> Context<'a> {
    /// Borrow one original message allocation scope for all nested native decoders.
    pub fn with_decode_scope<'b>(&'b self, scope: &'b DecodeScope) -> Context<'b> {
        Context {
            namespaces: self.namespaces,
            loaders: self.loaders,
            options: self.options.with_scope(scope),
            aliases: self.aliases,
            index_map: self.index_map,
        }
    }

    /// Constructor. Prefer to use `ContextOwned` to avoid having to juggle
    /// NamespaceMap and TypeLoaderCollection yourself.
    pub fn new(
        namespaces: &'a NamespaceMap,
        loaders: &'a TypeLoaderCollection,
        options: DecodingOptions<'a>,
    ) -> Self {
        Self {
            namespaces,
            loaders,
            options,
            aliases: None,
            index_map: None,
        }
    }

    #[cfg(feature = "json")]
    /// Try to load a type dynamically from JSON, returning an error if no
    /// matching type loader was found.
    pub fn load_from_json(
        &self,
        node_id: &NodeId,
        stream: &mut crate::json::JsonStreamReader<&mut dyn Read>,
    ) -> crate::EncodingResult<ExtensionObject> {
        for loader in self.loaders {
            if let Some(r) = loader.load_from_json(node_id, stream, self) {
                return r;
            }
        }
        Err(Error::decoding(format!(
            "No type loader defined for {node_id}"
        )))
    }

    /// Try to load a type dynamically from OPC-UA binary, returning an error if no
    /// matching type loader was found.
    pub fn load_from_binary(
        &self,
        node_id: &NodeId,
        stream: &mut dyn Read,
        length: Option<usize>,
    ) -> crate::EncodingResult<ExtensionObject> {
        let limit = match length {
            Some(length) => u64::try_from(length).map_err(Error::decoding)?,
            None => u64::MAX,
        };
        let mut body = stream.take(limit);
        for loader in self.loaders {
            if let Some(result) = loader.load_from_binary(node_id, &mut body, self, length) {
                let value = result?;
                if length.is_some() && body.limit() != 0 {
                    return Err(Error::decoding(
                        "ExtensionObject body length differs from its decoded type",
                    ));
                }
                return Ok(value);
            }
        }
        Err(Error::decoding(format!(
            "No type loader defined for {node_id}"
        )))
    }

    #[cfg(feature = "xml")]
    /// Try to load a type dynamically from XML, returning an error if no
    /// matching type loader was found.
    pub fn load_from_xml(
        &self,
        node_id: &NodeId,
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn std::io::Read>,
        name: &str,
    ) -> crate::EncodingResult<ExtensionObject> {
        for loader in self.loaders {
            if let Some(r) = loader.load_from_xml(node_id, stream, self, name) {
                return r;
            }
        }
        Err(Error::decoding(format!(
            "No type loader defined for {node_id}"
        )))
    }

    /// Get the decoding options.
    pub fn options(&self) -> &DecodingOptions<'a> {
        &self.options
    }

    /// Get the namespace map.
    pub fn namespaces(&self) -> &'a NamespaceMap {
        self.namespaces
    }

    /// Set the index map used for resolving namespace indices during XML decoding.
    pub fn set_index_map(&mut self, index_map: &'a [(u16, u16)]) {
        self.index_map = Some(index_map);
    }

    /// Set the alias table used for resolving node ID aliases during XML decoding.
    pub fn set_aliases(&mut self, aliases: &'a HashMap<String, String>) {
        self.aliases = Some(aliases);
    }

    /// Resolve the given namespace index to the real, server namespace index.
    /// Used when loading nodeset files.
    pub fn resolve_namespace_index(
        &self,
        index_in_node_set: u16,
    ) -> Result<u16, UninitializedIndex> {
        if index_in_node_set == 0 {
            return Ok(0);
        }

        let Some(index_map) = self.index_map else {
            return Ok(index_in_node_set);
        };
        index_map
            .binary_search_by_key(&index_in_node_set, |entry| entry.0)
            .map(|position| index_map[position].1)
            .map_err(|_| UninitializedIndex(index_in_node_set))
    }

    /// Look up namespace index in reverse, finding the index in the node set
    /// given the index in the server.
    pub fn resolve_namespace_index_inverse(
        &self,
        index_in_server: u16,
    ) -> Result<u16, UninitializedIndex> {
        if index_in_server == 0 {
            return Ok(0);
        }

        let Some(index_map) = self.index_map else {
            return Ok(index_in_server);
        };
        let Some((idx, _)) = index_map
            .iter()
            .find(|(_, value)| *value == index_in_server)
        else {
            return Err(UninitializedIndex(index_in_server));
        };
        Ok(*idx)
    }

    /// Resolve a node ID alias, if the alias table is registered.
    /// Only used for XML decoding when loading nodeset files.
    pub fn resolve_alias<'b>(&self, node_id_str: &'b str) -> &'b str
    where
        'a: 'b,
    {
        if let Some(aliases) = self.aliases {
            if let Some(alias) = aliases.get(node_id_str) {
                return alias.as_str();
            }
        }
        node_id_str
    }

    /// Resolve a node ID alias in inverse, getting the alias value given the node ID.
    pub fn resolve_alias_inverse<'b>(&self, node_id_str: &'b str) -> &'b str
    where
        'a: 'b,
    {
        if let Some(aliases) = self.aliases {
            for (k, v) in aliases.iter() {
                if v == node_id_str {
                    return k.as_str();
                }
            }
        }
        node_id_str
    }

    /// Borrow the same policy and active depth while preserving source-time wire semantics.
    pub fn with_zero_offset(&self) -> Context<'_> {
        let mut context = Context::from(self);
        context.options.client_offset = TimeDelta::zero();
        context
    }

    /// Begin a retained value in the exact original decode or standalone Context domain.
    /// This creates no replacement budget and never resets the current decoder policy.
    pub fn allocation_scope(&self) -> EncodingResult<DecodeScope> {
        match self.options.allocation {
            Some(original) => original.child(),
            None => Ok(DecodeScope::new(self.namespaces.allocation_budget())),
        }
    }
}
