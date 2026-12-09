package spatialplugin

import (
	"encoding/json"
	"fmt"
)

// ProtocolVersion matches spatial_plugin_protocol::PROTOCOL_VERSION.
const ProtocolVersion uint32 = 1

// Standard host<->plugin JSON-RPC 2.0 method names.
const (
	MethodPluginAuth      = "plugin.auth"
	MethodPluginHello     = "plugin.hello"
	MethodPluginConfigure = "plugin.configure"
	MethodPluginHealth    = "plugin.health"
	MethodPluginShutdown  = "plugin.shutdown"
	MethodPluginHeartbeat = "plugin.heartbeat"
	MethodPluginActivity  = "plugin.activity"
	MethodPluginLog       = "plugin.log"

	MethodSourceSchema   = "source.schema"
	MethodSourceValidate = "source.validate"
	MethodSourceIngest   = "source.ingest"
	MethodSourceItems    = "source.items"
	MethodSourceCredit   = "source.credit"

	MethodMediaResolveStream = "media.resolve_stream"
	MethodMediaDownload      = "media.download"
	MethodMediaFetch         = "media.fetch"

	MethodEnrichBatch   = "enrich.batch"
	MethodLayoutProject = "layout.project"

	MethodActionList    = "action.list"
	MethodActionState   = "action.state"
	MethodActionExecute = "action.execute"
	MethodActionCancel  = "action.cancel"

	MethodHostReadItem = "host.read_item"
	MethodHostYieldAck = "host.yield_ack"

	MethodCancelRequest = "$/cancelRequest"
)

// AcceptSelector declares which representations an enricher consumes.
type AcceptSelector struct {
	Role       string   `json:"role"`
	Mime       []string `json:"mime"`
	Access     []string `json:"access"`
	Fetch      bool     `json:"fetch"`
	Extensions []string `json:"extensions"`
}

// ContentStamp is a tagged content fingerprint matching ContentStamp in Rust.
type ContentStamp struct {
	Kind    string `json:"kind"`
	Dev     uint64 `json:"dev,omitempty"`
	Ino     uint64 `json:"ino,omitempty"`
	Size    uint64 `json:"size,omitempty"`
	MtimeNS int64  `json:"mtime_ns,omitempty"`
	Version string `json:"version,omitempty"`
	SHA256  string `json:"sha256,omitempty"`
}

// MarshalJSON writes exact fields for each ContentStamp variant (even zero values).
func (c ContentStamp) MarshalJSON() ([]byte, error) {
	switch c.Kind {
	case "file":
		return json.Marshal(struct {
			Kind    string `json:"kind"`
			Dev     uint64 `json:"dev"`
			Ino     uint64 `json:"ino"`
			Size    uint64 `json:"size"`
			MtimeNS int64  `json:"mtime_ns"`
		}{"file", c.Dev, c.Ino, c.Size, c.MtimeNS})
	case "stream":
		return json.Marshal(struct {
			Kind    string `json:"kind"`
			Version string `json:"version"`
		}{"stream", c.Version})
	case "digest":
		return json.Marshal(struct {
			Kind   string `json:"kind"`
			SHA256 string `json:"sha256"`
		}{"digest", c.SHA256})
	default:
		return nil, fmt.Errorf("unknown ContentStamp kind %q", c.Kind)
	}
}

// RepresentationAccess is a tagged enum matching RepresentationAccess in Rust.
type RepresentationAccess struct {
	Kind   string `json:"kind"`
	Path   string `json:"path,omitempty"`
	Handle string `json:"handle,omitempty"`
	Text   string `json:"text,omitempty"`
}

// FilePathAccess constructs a file_path RepresentationAccess.
func FilePathAccess(path string) RepresentationAccess {
	return RepresentationAccess{Kind: "file_path", Path: path}
}

// PluginStreamAccess constructs a plugin_stream RepresentationAccess.
func PluginStreamAccess(handle string) RepresentationAccess {
	return RepresentationAccess{Kind: "plugin_stream", Handle: handle}
}

// InlineTextAccess constructs an inline_text RepresentationAccess.
func InlineTextAccess(text string) RepresentationAccess {
	return RepresentationAccess{Kind: "inline_text", Text: text}
}

// MarshalJSON writes exact tagged fields for each RepresentationAccess variant.
func (a RepresentationAccess) MarshalJSON() ([]byte, error) {
	switch a.Kind {
	case "file_path":
		return json.Marshal(struct {
			Kind string `json:"kind"`
			Path string `json:"path"`
		}{"file_path", a.Path})
	case "plugin_stream":
		return json.Marshal(struct {
			Kind   string `json:"kind"`
			Handle string `json:"handle"`
		}{"plugin_stream", a.Handle})
	case "inline_text":
		return json.Marshal(struct {
			Kind string `json:"kind"`
			Text string `json:"text"`
		}{"inline_text", a.Text})
	default:
		return nil, fmt.Errorf("unknown RepresentationAccess kind %q", a.Kind)
	}
}

// Representation describes one media representation attached to an item.
type Representation struct {
	Role            string               `json:"role"`
	Mime            string               `json:"mime"`
	Access          RepresentationAccess `json:"access"`
	Stamp           *ContentStamp        `json:"stamp,omitempty"`
	Width           *uint32              `json:"width,omitempty"`
	Height          *uint32              `json:"height,omitempty"`
	DurationSeconds *float32             `json:"duration_seconds,omitempty"`
}

// FilePath returns the path when Access is file_path.
func (r Representation) FilePath() (string, bool) {
	if r.Access.Kind == "file_path" {
		return r.Access.Path, true
	}
	return "", false
}

// StreamHandle returns the stream handle when Access is plugin_stream.
func (r Representation) StreamHandle() (string, bool) {
	if r.Access.Kind == "plugin_stream" {
		return r.Access.Handle, true
	}
	return "", false
}

// InlineText returns inline text when Access is inline_text.
func (r Representation) InlineText() (string, bool) {
	if r.Access.Kind == "inline_text" {
		return r.Access.Text, true
	}
	return "", false
}

// FacetSchema describes a facet column emitted by an enricher.
type FacetSchema struct {
	Key         string `json:"key"`
	DisplayName string `json:"display_name"`
	Kind        string `json:"kind"`
}

// FacetColumn matches FacetColumn in spatial_plugin_protocol::content.
type FacetColumn struct {
	Encoding          string   `json:"encoding"`
	Key               string   `json:"key"`
	DisplayName       string   `json:"display_name"`
	AttachmentID      uint32   `json:"attachment_id,omitempty"`
	Dict              []string `json:"dict,omitempty"`
	CodesAttachmentID uint32   `json:"codes_attachment_id,omitempty"`
	Codes             []uint32 `json:"codes,omitempty"`
	NullCode          uint32   `json:"null_code,omitempty"`
	Len               int      `json:"len,omitempty"`
}

// MarshalJSON encodes exact tagged fields for each FacetColumn encoding.
func (c FacetColumn) MarshalJSON() ([]byte, error) {
	switch c.Encoding {
	case "numeric_f32", "numeric_f64":
		return json.Marshal(struct {
			Encoding     string `json:"encoding"`
			Key          string `json:"key"`
			DisplayName  string `json:"display_name"`
			AttachmentID uint32 `json:"attachment_id"`
			Len          int    `json:"len"`
		}{c.Encoding, c.Key, c.DisplayName, c.AttachmentID, c.Len})
	case "categorical":
		dict := c.Dict
		if dict == nil {
			dict = []string{}
		}
		return json.Marshal(struct {
			Encoding          string   `json:"encoding"`
			Key               string   `json:"key"`
			DisplayName       string   `json:"display_name"`
			Dict              []string `json:"dict"`
			CodesAttachmentID uint32   `json:"codes_attachment_id"`
			NullCode          uint32   `json:"null_code"`
			Len               int      `json:"len"`
		}{c.Encoding, c.Key, c.DisplayName, dict, c.CodesAttachmentID, c.NullCode, c.Len})
	case "categorical_inline":
		dict := c.Dict
		if dict == nil {
			dict = []string{}
		}
		codes := c.Codes
		if codes == nil {
			codes = []uint32{}
		}
		return json.Marshal(struct {
			Encoding    string   `json:"encoding"`
			Key         string   `json:"key"`
			DisplayName string   `json:"display_name"`
			Dict        []string `json:"dict"`
			Codes       []uint32 `json:"codes"`
			NullCode    uint32   `json:"null_code"`
		}{c.Encoding, c.Key, c.DisplayName, dict, codes, c.NullCode})
	default:
		return nil, fmt.Errorf("unknown FacetColumn encoding %q", c.Encoding)
	}
}

// DecodeNumeric decodes a numeric_f32 column using the message's binary attachments.
func (c FacetColumn) DecodeNumeric(att *MessageAttachments) ([]float32, error) {
	if c.Encoding != "numeric_f32" {
		return nil, fmt.Errorf("column %q has encoding %q, expected numeric_f32", c.Key, c.Encoding)
	}
	return att.DecodeF32(c.AttachmentID, c.Len)
}

// DecodeNumericF64 decodes a numeric_f64 column using the message's binary attachments.
func (c FacetColumn) DecodeNumericF64(att *MessageAttachments) ([]float64, error) {
	if c.Encoding != "numeric_f64" {
		return nil, fmt.Errorf("column %q has encoding %q, expected numeric_f64", c.Key, c.Encoding)
	}
	return att.DecodeF64(c.AttachmentID, c.Len)
}

// DecodeCategorical decodes a categorical or categorical_inline column into string pointers
// (nil represents NullCode).
func (c FacetColumn) DecodeCategorical(att *MessageAttachments) ([]*string, error) {
	var codes []uint32
	switch c.Encoding {
	case "categorical_inline":
		codes = c.Codes
	case "categorical":
		var err error
		codes, err = att.DecodeU32(c.CodesAttachmentID, c.Len)
		if err != nil {
			return nil, err
		}
	default:
		return nil, fmt.Errorf("column %q has encoding %q, expected categorical", c.Key, c.Encoding)
	}
	out := make([]*string, len(codes))
	for i, code := range codes {
		if code == c.NullCode || int(code) >= len(c.Dict) {
			out[i] = nil
			continue
		}
		val := c.Dict[code]
		out[i] = &val
	}
	return out, nil
}

// EnricherItemState matches EnricherItemState in spatial_plugin_protocol::content.
type EnricherItemState struct {
	State  string `json:"state"`
	Reason string `json:"reason,omitempty"`
}

// StatePending constructs a pending EnricherItemState.
func StatePending() *EnricherItemState {
	return &EnricherItemState{State: "pending"}
}

// StateNotApplicable constructs an "n/a" EnricherItemState with reason.
func StateNotApplicable(reason string) *EnricherItemState {
	return &EnricherItemState{State: "n/a", Reason: reason}
}

// StateFailed constructs a "failed" EnricherItemState with reason.
func StateFailed(reason string) *EnricherItemState {
	return &EnricherItemState{State: "failed", Reason: reason}
}

// MarshalJSON writes exact fields for each EnricherItemState variant.
func (s EnricherItemState) MarshalJSON() ([]byte, error) {
	switch s.State {
	case "pending", "done":
		return json.Marshal(struct {
			State string `json:"state"`
		}{s.State})
	case "n/a", "failed":
		return json.Marshal(struct {
			State  string `json:"state"`
			Reason string `json:"reason"`
		}{s.State, s.Reason})
	default:
		return nil, fmt.Errorf("unknown EnricherItemState %q", s.State)
	}
}

// ---------------------------------------------------------------------------
// Lifecycle payloads
// ---------------------------------------------------------------------------

type PluginHelloParams struct {
	ProtocolVersion uint32  `json:"protocol_version"`
	HostVersion     string  `json:"host_version"`
	PluginID        string  `json:"plugin_id"`
	Alias           string  `json:"alias"`
	DataDir         string  `json:"data_dir"`
	Token           *string `json:"token,omitempty"`
}

type PluginHelloResult struct {
	ProtocolVersion uint32   `json:"protocol_version"`
	PluginVersion   string   `json:"plugin_version"`
	Capabilities    []string `json:"capabilities"`
	CacheVersion    *string  `json:"cache_version,omitempty"`
}

type PluginConfigureParams struct {
	Settings  map[string]any `json:"settings"`
	ConfigRev uint64         `json:"config_rev"`
}

type PluginHealthResult struct {
	OK      bool    `json:"ok"`
	Message *string `json:"message,omitempty"`
}

type PluginActivityNotice struct {
	BusyLocalGPU   bool    `json:"busy_local_gpu"`
	LocalGPUShared bool    `json:"local_gpu_shared"`
	EvictToMiB     *uint32 `json:"evict_to_mib,omitempty"`
	ActiveJobs     uint32  `json:"active_jobs"`
	Message        *string `json:"message,omitempty"`
}

// ---------------------------------------------------------------------------
// Source & media payloads
// ---------------------------------------------------------------------------

type SourceEntry struct {
	PluginID string         `json:"plugin_id"`
	EntryID  string         `json:"entry_id"`
	Config   map[string]any `json:"config"`
}

type SourceItem struct {
	ItemKey         string           `json:"item_key"`
	PrimaryKind     string           `json:"primary_kind"`
	Status          string           `json:"status"`
	LocalFile       *string          `json:"local_file,omitempty"`
	FaceLabel       *string          `json:"face_label,omitempty"`
	Representations []Representation `json:"representations"`
	Facets          map[string]any   `json:"facets"`
	Caps            []string         `json:"caps"`
}

type SourceIngestParams struct {
	IngestID     uint64        `json:"ingest_id"`
	Entries      []SourceEntry `json:"entries"`
	CreditWindow uint32        `json:"credit_window"`
}

type SourceItemsBatchParams struct {
	IngestID        uint64       `json:"ingest_id"`
	Seq             uint64       `json:"seq"`
	Items           []SourceItem `json:"items"`
	Removals        []string     `json:"removals"`
	ProgressMessage *string      `json:"progress_message,omitempty"`
	Complete        bool         `json:"complete"`
}

type SourceValidateParams struct {
	Config map[string]any `json:"config"`
}

type SourceValidateResult struct {
	Valid      bool           `json:"valid"`
	Normalized map[string]any `json:"normalized,omitempty"`
	Error      *string        `json:"error,omitempty"`
}

type SourceSchema struct {
	PluginID           string         `json:"plugin_id"`
	Alias              string         `json:"alias"`
	Label              string         `json:"label"`
	Description        string         `json:"description"`
	Widgets            []any          `json:"widgets"`
	VisibleWhen        map[string]any `json:"visible_when,omitempty"`
	UsesBrowserCookies bool           `json:"uses_browser_cookies"`
}

type MediaInput struct {
	URL         string      `json:"url"`
	HTTPHeaders [][2]string `json:"http_headers"`
}

type MediaStream struct {
	Video MediaInput  `json:"video"`
	Audio *MediaInput `json:"audio,omitempty"`
}

type MediaDownload struct {
	SavedPath string `json:"saved_path"`
}

type MediaResolveStreamParams struct {
	ItemKey string `json:"item_key"`
	Handle  string `json:"handle"`
}

type MediaDownloadParams struct {
	ItemKey   string  `json:"item_key"`
	Handle    string  `json:"handle"`
	Directory *string `json:"directory,omitempty"`
}

type MediaFetchParams struct {
	ItemKey string `json:"item_key"`
	Handle  string `json:"handle"`
	Role    string `json:"role"`
	Mime    string `json:"mime"`
}

type MediaFetchResult struct {
	Path  string        `json:"path"`
	Mime  string        `json:"mime"`
	Stamp *ContentStamp `json:"stamp,omitempty"`
}

// ---------------------------------------------------------------------------
// Enricher payloads
// ---------------------------------------------------------------------------

// EnrichResultOptions configures an EnrichItemOutput built via EnrichBatchItem.Result.
type EnrichResultOptions struct {
	Attributes        map[string]any
	Scores            map[string]float32
	Representations   []Representation
	State             *EnricherItemState
	BackgroundPending bool
}

// EnrichBatchItem represents one item in an enrich.batch request.
type EnrichBatchItem struct {
	ItemID    uint64         `json:"item_id"`
	ItemKey   string         `json:"item_key"`
	ItemRev   uint64         `json:"item_rev"`
	Gen       string         `json:"gen"`
	Repr      Representation `json:"repr"`
	Facets    map[string]any `json:"facets"`
	RequestID uint64         `json:"-"`
}

// Result builds an EnrichItemOutput auto-filling ItemID, RequestID, and Gen.
func (item EnrichBatchItem) Result(opts EnrichResultOptions) EnrichItemOutput {
	state := opts.State
	if state != nil && state.State == "done" {
		state = nil
	}
	return EnrichItemOutput{
		ItemID:            item.ItemID,
		RequestID:         item.RequestID,
		Gen:               item.Gen,
		Attributes:        opts.Attributes,
		Scores:            opts.Scores,
		Representations:   opts.Representations,
		State:             state,
		BackgroundPending: opts.BackgroundPending,
	}
}

// NotApplicableResult builds an "n/a" EnrichItemOutput with auto-filled fencing fields.
func (item EnrichBatchItem) NotApplicableResult(reason string) EnrichItemOutput {
	return item.Result(EnrichResultOptions{State: StateNotApplicable(reason)})
}

// FailedResult builds a "failed" EnrichItemOutput with auto-filled fencing fields.
func (item EnrichBatchItem) FailedResult(reason string) EnrichItemOutput {
	return item.Result(EnrichResultOptions{State: StateFailed(reason)})
}

type EnrichBatchParams struct {
	EnricherID    string              `json:"enricher_id"`
	RequestID     uint64              `json:"request_id"`
	Items         []EnrichBatchItem   `json:"items"`
	ControlValues map[string]any      `json:"control_values"`
	LendGPU       bool                `json:"lend_gpu,omitempty"`
	LendGPUEpoch  uint64              `json:"lend_gpu_epoch,omitempty"`
	Attachments   *MessageAttachments `json:"-"`
}

type EnrichItemOutput struct {
	ItemID            uint64             `json:"item_id"`
	RequestID         uint64             `json:"request_id"`
	Gen               string             `json:"gen"`
	Attributes        map[string]any     `json:"attributes,omitempty"`
	Scores            map[string]float32 `json:"scores,omitempty"`
	Representations   []Representation   `json:"representations,omitempty"`
	State             *EnricherItemState `json:"state,omitempty"`
	BackgroundPending bool               `json:"background_pending,omitempty"`
}

type EnrichBatchResult struct {
	Results      []EnrichItemOutput `json:"results"`
	Sections     []json.RawMessage  `json:"sections,omitempty"`
	FacetSchemas []FacetSchema      `json:"facet_schemas,omitempty"`
}

// ---------------------------------------------------------------------------
// Layout payloads
// ---------------------------------------------------------------------------

type LayoutProjectParams struct {
	LayoutID          string              `json:"layout_id"`
	ItemIDs           []uint64            `json:"item_ids"`
	FacetColumns      []FacetColumn       `json:"facet_columns"`
	ControlValues     map[string]any      `json:"control_values"`
	Activated         *string             `json:"activated,omitempty"`
	Offset            int                 `json:"offset"`
	Limit             int                 `json:"limit"`
	PlaceScoreChannel *string             `json:"place_score_channel,omitempty"`
	Attachments       *MessageAttachments `json:"-"`
}

// Column finds a FacetColumn by key.
func (p *LayoutProjectParams) Column(key string) (FacetColumn, bool) {
	for _, col := range p.FacetColumns {
		if col.Key == key {
			return col, true
		}
	}
	return FacetColumn{}, false
}

// NumericColumn decodes a numeric_f32 FacetColumn by key.
func (p *LayoutProjectParams) NumericColumn(key string) ([]float32, error) {
	col, ok := p.Column(key)
	if !ok {
		return nil, fmt.Errorf("missing facet column %q", key)
	}
	return col.DecodeNumeric(p.Attachments)
}

// NumericColumnF64 decodes a numeric_f64 FacetColumn by key.
func (p *LayoutProjectParams) NumericColumnF64(key string) ([]float64, error) {
	col, ok := p.Column(key)
	if !ok {
		return nil, fmt.Errorf("missing facet column %q", key)
	}
	return col.DecodeNumericF64(p.Attachments)
}

// CategoricalColumn decodes a categorical FacetColumn by key.
func (p *LayoutProjectParams) CategoricalColumn(key string) ([]*string, error) {
	col, ok := p.Column(key)
	if !ok {
		return nil, fmt.Errorf("missing facet column %q", key)
	}
	return col.DecodeCategorical(p.Attachments)
}

type PointGroup struct {
	Key    string     `json:"key"`
	Index  [3]uint32  `json:"index"`
	Offset [3]float32 `json:"offset"`
}

type StatLine struct {
	Label string `json:"label"`
	Value string `json:"value"`
}

type LayoutPointOutput struct {
	ItemID           uint64      `json:"item_id"`
	Position         [3]float32  `json:"position"`
	Group            *PointGroup `json:"group,omitempty"`
	CoordinateLabels [3]*string  `json:"coordinate_labels"`
	MutablePosition  bool        `json:"mutable_position"`
}

type LayoutProjectResult struct {
	FrameID         string              `json:"frame_id"`
	AxisLabels      [3]*string          `json:"axis_labels"`
	AxisPoleLabels  *[3]*[2]string      `json:"axis_pole_labels,omitempty"`
	Points          []LayoutPointOutput `json:"points"`
	SyntheticPoints []json.RawMessage   `json:"synthetic_points,omitempty"`
	UnmappedReasons map[uint64]string   `json:"unmapped_reasons,omitempty"`
	ScoreAxis       string              `json:"score_axis"`
	Summary         string              `json:"summary"`
	Stats           []StatLine          `json:"stats"`
	LayoutHint      string              `json:"layout_hint"`
	Sections        []json.RawMessage   `json:"sections"`
	Error           *string             `json:"error,omitempty"`
	ClearDrafts     bool                `json:"clear_drafts"`
}

// ---------------------------------------------------------------------------
// Action payloads
// ---------------------------------------------------------------------------

type ActionDescriptor struct {
	ID           string         `json:"id"`
	PluginID     string         `json:"plugin_id"`
	Label        string         `json:"label"`
	Section      string         `json:"section"`
	Kind         string         `json:"kind"`
	Scope        string         `json:"scope"`
	When         map[string]any `json:"when"`
	Effects      []string       `json:"effects"`
	DynamicState bool           `json:"dynamic_state"`
	Value        *string        `json:"value,omitempty"`
	Disabled     bool           `json:"disabled"`
}

type ActionListResult struct {
	Actions []ActionDescriptor `json:"actions"`
}

type ActionStateParams struct {
	ItemKey string `json:"item_key"`
}

type ActionJobState struct {
	Status     string   `json:"status"`
	Label      *string  `json:"label,omitempty"`
	Detail     *string  `json:"detail,omitempty"`
	ResultPath *string  `json:"result_path,omitempty"`
	Progress   *float32 `json:"progress,omitempty"`
}

type TypedEffect struct {
	Kind        string          `json:"kind"`
	Text        string          `json:"text,omitempty"`
	URL         string          `json:"url,omitempty"`
	Path        string          `json:"path,omitempty"`
	Entries     []SourceEntry   `json:"entries,omitempty"`
	Mode        string          `json:"mode,omitempty"`
	PushHistory bool            `json:"push_history,omitempty"`
	Message     string          `json:"message,omitempty"`
	IsError     bool            `json:"is_error,omitempty"`
	JobID       string          `json:"job_id,omitempty"`
	State       *ActionJobState `json:"state,omitempty"`
}

type ActionExecuteParams struct {
	ActionID          string        `json:"action_id"`
	JobID             string        `json:"job_id"`
	ItemKeys          []string      `json:"item_keys"`
	CurrentEntries    []SourceEntry `json:"current_entries"`
	DownloadDirectory *string       `json:"download_directory,omitempty"`
	Value             any           `json:"value,omitempty"`
}

type ActionExecuteResult struct {
	Effects []TypedEffect   `json:"effects"`
	State   *ActionJobState `json:"state,omitempty"`
}

type ActionCancelParams struct {
	JobID string `json:"job_id"`
}
