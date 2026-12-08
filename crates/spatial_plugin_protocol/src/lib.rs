//! Shared host-plugin protocol: canonical identity, manifests, lockfiles,
//! framed JSON-RPC + binary attachments, content representations, facet
//! columns, and lossless JSON-AST Schema v2 panel composition.

pub mod content;
pub mod framing;
pub mod identity;
pub mod manifest;
pub mod panel_ast;

pub use content::{
    ActionCancelParams, ActionExecuteParams, ActionExecuteResult, ActionListResult,
    ActionStateParams, ContentStamp, EnrichBatchItem, EnrichBatchParams, EnrichBatchResult,
    EnrichItemOutput, EnricherItemState, FacetColumn, FacetColumnHeader, FacetSchema, FacetValue,
    FacetValueKind, LayoutPointOutput, LayoutProjectParams, LayoutProjectResult, LayoutScore,
    LayoutScores, MediaDownloadParams, MediaFetchParams, MediaFetchResult,
    MediaResolveStreamParams, PluginActivityNotice, PluginConfigureParams, PluginHealthResult,
    PluginHelloParams, PluginHelloResult, Representation, RepresentationAccess, RepresentationRole,
    ScoreAxisPolicy, SourceIngestParams, SourceItem, SourceItemsBatchParams, SourceValidateParams,
    SourceValidateResult, PROTOCOL_VERSION,
};
pub use framing::{
    read_frame, write_binary_attachment, write_frame, write_json_rpc, BinaryAttachmentHeader,
    CancelParams, Frame, FrameError, FrameKind, MemoryBudget, MemoryReservation, RpcError, RpcId,
    RpcMessage, RpcNotification, RpcRequest, RpcResponse, DEFAULT_PLUGIN_MEMORY_BUDGET,
    MAX_FRAME_BYTES,
};
pub use identity::{
    CanonicalPluginId, IdentityError, ItemKey, PluginAlias, VersionTag, RESERVED_HOST_PREFIX,
    WIDGET_NAMESPACE_SEP,
};
pub use manifest::{
    AcceptSelector, ActionDecl, DependencySpec, EnricherDecl, EnricherResource, LayoutDecl,
    LayoutFacetInputs, LockedPlugin, ManifestError, PluginManifest, PluginPermissions,
    PluginUserConfig, PluginsConfig, PluginsLockfile, ReleaseAssetDecl, SourceDecl,
};
pub use panel_ast::{
    compose_plugin_sections, namespace_section_json, strip_plugin_controls, ComposedPanelResult,
    PanelAstError, PluginSectionInput,
};
