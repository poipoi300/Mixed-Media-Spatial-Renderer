package spatialplugin

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
	"sync"
	"sync/atomic"
)

// Handler signatures for plugin roles.
type (
	EnricherHandler           func(ctx context.Context, pctx *Context, batch *EnrichBatchParams) (*EnrichBatchResult, error)
	SourceHandler             func(ctx context.Context, pctx *Context, params *SourceIngestParams) (any, error)
	SourceSchemaHandler       func(ctx context.Context, pctx *Context) (*SourceSchema, error)
	SourceValidateHandler     func(ctx context.Context, pctx *Context, params *SourceValidateParams) (*SourceValidateResult, error)
	LayoutHandler             func(ctx context.Context, pctx *Context, params *LayoutProjectParams) (*LayoutProjectResult, error)
	ActionExecuteHandler      func(ctx context.Context, pctx *Context, params *ActionExecuteParams) (*ActionExecuteResult, error)
	ActionStateHandler        func(ctx context.Context, pctx *Context, params *ActionStateParams) (*ActionListResult, error)
	ActionCancelHandler       func(ctx context.Context, pctx *Context, params *ActionCancelParams) error
	ConfigureHandler          func(ctx context.Context, pctx *Context, params *PluginConfigureParams) error
	HealthHandler             func(ctx context.Context, pctx *Context) (*PluginHealthResult, error)
	ShutdownHandler           func(ctx context.Context, pctx *Context) error
	MediaResolveStreamHandler func(ctx context.Context, pctx *Context, params *MediaResolveStreamParams) (*MediaStream, error)
	MediaDownloadHandler      func(ctx context.Context, pctx *Context, params *MediaDownloadParams) (*MediaDownload, error)
	MediaFetchHandler         func(ctx context.Context, pctx *Context, params *MediaFetchParams) (*MediaFetchResult, error)
	RawMethodHandler          func(ctx context.Context, pctx *Context, params json.RawMessage, attachments *MessageAttachments) (any, error)
)

// Option configures a Plugin at construction time.
type Option func(*Plugin)

func WithID(id string) Option              { return func(p *Plugin) { p.pluginID = id } }
func WithAlias(alias string) Option        { return func(p *Plugin) { p.alias = alias } }
func WithVersion(version string) Option    { return func(p *Plugin) { p.version = version } }
func WithPluginDir(dir string) Option      { return func(p *Plugin) { p.pluginDir = dir } }
func WithDataDir(dir string) Option        { return func(p *Plugin) { p.dataDir = dir } }
func WithCacheVersion(ver string) Option   { return func(p *Plugin) { p.cacheVersion = &ver } }
func WithMemoryBudget(bytes uint64) Option { return func(p *Plugin) { p.memoryBudget = bytes } }
func WithCapabilities(caps ...string) Option {
	return func(p *Plugin) { p.extraCaps = append(p.extraCaps, caps...) }
}

type sourceReg struct {
	id      string
	label   string
	handler SourceHandler
}

type layoutReg struct {
	id      string
	label   string
	handler LayoutHandler
}

type actionReg struct {
	desc    ActionDescriptor
	handler ActionExecuteHandler
}

// Plugin holds registered handlers and serves the spatial_host RPC protocol.
type Plugin struct {
	mu           sync.RWMutex
	pluginID     string
	alias        string
	version      string
	pluginDir    string
	dataDir      string
	cacheVersion *string
	memoryBudget uint64
	extraCaps    []string

	enrichers     map[string]EnricherHandler
	sources       map[string]sourceReg
	layouts       map[string]layoutReg
	actions       map[string]actionReg
	customMethods map[string]RawMethodHandler

	configureHandler          ConfigureHandler
	healthHandler             HealthHandler
	shutdownHandler           ShutdownHandler
	sourceSchemaHandler       SourceSchemaHandler
	sourceValidateHandler     SourceValidateHandler
	mediaResolveStreamHandler MediaResolveStreamHandler
	mediaDownloadHandler      MediaDownloadHandler
	mediaFetchHandler         MediaFetchHandler
	actionStateHandler        ActionStateHandler
	actionCancelHandler       ActionCancelHandler
}

// New constructs a Plugin initialized from environment variables and options.
func New(opts ...Option) *Plugin {
	cwd, _ := os.Getwd()
	pluginDir := strings.TrimSpace(os.Getenv(EnvPluginDir))
	if pluginDir == "" {
		pluginDir = cwd
	}
	dataDir := strings.TrimSpace(os.Getenv(EnvDataDir))
	if dataDir == "" {
		dataDir = pluginDir
	}
	pluginID := strings.TrimSpace(os.Getenv(EnvPluginID))
	if pluginID == "" {
		pluginID = "plugin"
	}
	alias := strings.TrimSpace(os.Getenv(EnvPluginAlias))
	if alias == "" {
		alias = pluginID
	}

	p := &Plugin{
		pluginID:      pluginID,
		alias:         alias,
		version:       "0.1.0",
		pluginDir:     pluginDir,
		dataDir:       dataDir,
		memoryBudget:  DefaultPluginMemoryBudget,
		enrichers:     make(map[string]EnricherHandler),
		sources:       make(map[string]sourceReg),
		layouts:       make(map[string]layoutReg),
		actions:       make(map[string]actionReg),
		customMethods: make(map[string]RawMethodHandler),
	}
	for _, opt := range opts {
		opt(p)
	}
	return p
}

func (p *Plugin) HandleEnricher(id string, h EnricherHandler) { p.enrichers[id] = h }
func (p *Plugin) HandleSource(id, label string, h SourceHandler) {
	p.sources[id] = sourceReg{id: id, label: label, handler: h}
}
func (p *Plugin) HandleSourceSchema(h SourceSchemaHandler)     { p.sourceSchemaHandler = h }
func (p *Plugin) HandleSourceValidate(h SourceValidateHandler) { p.sourceValidateHandler = h }
func (p *Plugin) HandleLayout(id, label string, h LayoutHandler) {
	p.layouts[id] = layoutReg{id: id, label: label, handler: h}
}
func (p *Plugin) HandleAction(d ActionDescriptor, h ActionExecuteHandler) {
	p.actions[d.ID] = actionReg{desc: d, handler: h}
}
func (p *Plugin) HandleActionState(h ActionStateHandler)   { p.actionStateHandler = h }
func (p *Plugin) HandleActionCancel(h ActionCancelHandler) { p.actionCancelHandler = h }
func (p *Plugin) HandleConfigure(h ConfigureHandler)       { p.configureHandler = h }
func (p *Plugin) HandleHealth(h HealthHandler)             { p.healthHandler = h }
func (p *Plugin) HandleShutdown(h ShutdownHandler)         { p.shutdownHandler = h }
func (p *Plugin) HandleMediaResolveStream(h MediaResolveStreamHandler) {
	p.mediaResolveStreamHandler = h
}
func (p *Plugin) HandleMediaDownload(h MediaDownloadHandler)     { p.mediaDownloadHandler = h }
func (p *Plugin) HandleMediaFetch(h MediaFetchHandler)           { p.mediaFetchHandler = h }
func (p *Plugin) HandleMethod(method string, h RawMethodHandler) { p.customMethods[method] = h }

// DeclaredCapabilities returns the list of roles advertised in plugin.hello.
func (p *Plugin) DeclaredCapabilities() []string {
	caps := make([]string, 0, 4+len(p.extraCaps))
	if len(p.sources) > 0 || p.sourceSchemaHandler != nil {
		caps = append(caps, "source")
	}
	if len(p.enrichers) > 0 {
		caps = append(caps, "enricher")
	}
	if len(p.layouts) > 0 {
		caps = append(caps, "layout")
	}
	if len(p.actions) > 0 {
		caps = append(caps, "action")
	}
	for _, extra := range p.extraCaps {
		found := false
		for _, existing := range caps {
			if existing == extra {
				found = true
				break
			}
		}
		if !found {
			caps = append(caps, extra)
		}
	}
	return caps
}

// Run opens the host transport from environment variables and serves RPC requests until shutdown/EOF.
func (p *Plugin) Run() error {
	conn, err := OpenHostTransport()
	if err != nil {
		return err
	}
	defer func() { _ = conn.Close() }()
	return p.RunOverConn(conn)
}

// RunOverConn serves RPC requests over an already-connected net.Conn.
func (p *Plugin) RunOverConn(conn net.Conn) error {
	return p.RunOverStreams(conn, conn)
}

// RunOverStreams serves RPC requests over any reader/writer pair (useful for unit tests).
func (p *Plugin) RunOverStreams(r io.Reader, w io.Writer) error {
	rt := newRuntime(p, r, w, NewMemoryBudget(p.memoryBudget))
	return rt.run()
}

// ---------------------------------------------------------------------------
// Context exposed to handlers
// ---------------------------------------------------------------------------

// Context provides host callback helpers to plugin handlers.
type Context struct {
	rt *pluginRuntime
}

func (c *Context) PluginID() string {
	c.rt.plugin.mu.RLock()
	defer c.rt.plugin.mu.RUnlock()
	return c.rt.plugin.pluginID
}

func (c *Context) Alias() string {
	c.rt.plugin.mu.RLock()
	defer c.rt.plugin.mu.RUnlock()
	return c.rt.plugin.alias
}

func (c *Context) PluginDir() string {
	c.rt.plugin.mu.RLock()
	defer c.rt.plugin.mu.RUnlock()
	return c.rt.plugin.pluginDir
}

func (c *Context) DataDir() string {
	c.rt.plugin.mu.RLock()
	defer c.rt.plugin.mu.RUnlock()
	return c.rt.plugin.dataDir
}

func (c *Context) LastYieldAck() uint64 {
	return c.rt.lastYieldAck.Load()
}

// Log sends a structured plugin.log notification to the host.
func (c *Context) Log(level, message string) error {
	return c.rt.sendNotification(MethodPluginLog, map[string]string{
		"level":   level,
		"message": message,
	})
}

// SendActivity sends a plugin.activity notification to the host.
func (c *Context) SendActivity(notice PluginActivityNotice) error {
	return c.rt.sendNotification(MethodPluginActivity, notice)
}

// SendSourceItems waits for source.credit availability (honoring ctx cancellation)
// and sends one source.items batch notification.
func (c *Context) SendSourceItems(ctx context.Context, batch SourceItemsBatchParams) error {
	if err := c.rt.acquireCredit(ctx, batch.IngestID); err != nil {
		return err
	}
	if batch.Items == nil {
		batch.Items = []SourceItem{}
	}
	if batch.Removals == nil {
		batch.Removals = []string{}
	}
	return c.rt.sendNotification(MethodSourceItems, batch)
}

// ReadItem invokes host.read_item to fetch representation bytes via binary attachment.
func (c *Context) ReadItem(ctx context.Context, itemID uint64, reprIndex int, maxBytes *int) (string, []byte, error) {
	params := map[string]any{
		"item_id":    itemID,
		"repr_index": reprIndex,
		"max_bytes":  maxBytes,
	}
	rawResult, attachments, err := c.rt.callHost(ctx, MethodHostReadItem, params, nil)
	if err != nil {
		return "", nil, err
	}
	defer attachments.Release()

	var resp struct {
		Mime         string `json:"mime"`
		Size         int    `json:"size"`
		AttachmentID uint32 `json:"attachment_id"`
	}
	if err := json.Unmarshal(rawResult, &resp); err != nil {
		return "", nil, fmt.Errorf("invalid host.read_item response: %w", err)
	}
	data, ok := attachments.Get(resp.AttachmentID)
	if !ok {
		return "", nil, fmt.Errorf("missing binary attachment %d for host.read_item", resp.AttachmentID)
	}
	copied := make([]byte, len(data))
	copy(copied, data)
	return resp.Mime, copied, nil
}

// ---------------------------------------------------------------------------
// Internal runtime (dedicated reader + writer goroutines + worker goroutines)
// ---------------------------------------------------------------------------

type outboundAttachment struct {
	msgID        uint64
	attachmentID uint32
	data         []byte
}

type outboundPacket struct {
	attachments []outboundAttachment
	message     any
	flushed     chan struct{}
}

type pendingHostResult struct {
	result      json.RawMessage
	attachments *MessageAttachments
	err         error
}

type pluginRuntime struct {
	plugin      *Plugin
	reader      io.Reader
	writer      io.Writer
	budget      *MemoryBudget
	attachments *AttachmentMap
	outbound    chan outboundPacket
	pctx        *Context

	stopOnce sync.Once
	stopCh   chan struct{}

	mu           sync.Mutex
	activeCancel map[string]context.CancelFunc
	activeByNum  map[uint64]context.CancelFunc
	actionJobs   map[string]context.CancelFunc
	nextHostID   uint64
	pendingHost  map[uint64]chan pendingHostResult

	creditMu sync.Mutex
	creditCv *sync.Cond
	credits  map[uint64]uint32

	lastYieldAck atomic.Uint64
	workers      sync.WaitGroup
}

func newRuntime(plugin *Plugin, r io.Reader, w io.Writer, budget *MemoryBudget) *pluginRuntime {
	rt := &pluginRuntime{
		plugin:       plugin,
		reader:       r,
		writer:       w,
		budget:       budget,
		attachments:  NewAttachmentMap(),
		outbound:     make(chan outboundPacket, 128),
		stopCh:       make(chan struct{}),
		activeCancel: make(map[string]context.CancelFunc),
		activeByNum:  make(map[uint64]context.CancelFunc),
		actionJobs:   make(map[string]context.CancelFunc),
		nextHostID:   1,
		pendingHost:  make(map[uint64]chan pendingHostResult),
		credits:      make(map[uint64]uint32),
	}
	rt.creditCv = sync.NewCond(&rt.creditMu)
	rt.pctx = &Context{rt: rt}
	return rt
}

func (rt *pluginRuntime) signalStop() {
	rt.stopOnce.Do(func() {
		close(rt.stopCh)
	})
}

func (rt *pluginRuntime) isStopped() bool {
	select {
	case <-rt.stopCh:
		return true
	default:
		return false
	}
}

func (rt *pluginRuntime) run() error {
	writerDone := make(chan struct{})
	go func() {
		defer close(writerDone)
		rt.writerLoop()
	}()

	var runErr error
	for !rt.isStopped() {
		frame, err := ReadFrame(rt.reader, rt.budget)
		if err != nil {
			if !errors.Is(err, io.EOF) && !errors.Is(err, net.ErrClosed) {
				runErr = err
			}
			break
		}
		if stop := rt.handleFrame(frame); stop {
			break
		}
	}

	rt.signalStop()
	rt.cancelAllInflight()
	rt.failPendingHostCalls(errors.New("transport closed"))
	rt.creditMu.Lock()
	rt.creditCv.Broadcast()
	rt.creditMu.Unlock()

	rt.workers.Wait()
	close(rt.outbound)
	<-writerDone
	rt.attachments.Clear()
	return runErr
}

func (rt *pluginRuntime) writerLoop() {
	for pkt := range rt.outbound {
		writeFailed := false
		for _, att := range pkt.attachments {
			if err := WriteBinaryAttachment(rt.writer, att.msgID, att.attachmentID, att.data); err != nil {
				writeFailed = true
				break
			}
		}
		if !writeFailed {
			if err := WriteJSONRPC(rt.writer, pkt.message); err != nil {
				writeFailed = true
			}
		}
		if pkt.flushed != nil {
			close(pkt.flushed)
		}
		if writeFailed {
			rt.signalStop()
		}
	}
}

func (rt *pluginRuntime) enqueue(msg any, attachments []outboundAttachment, waitFlush bool) error {
	var flushed chan struct{}
	if waitFlush {
		flushed = make(chan struct{})
	}
	pkt := outboundPacket{
		attachments: attachments,
		message:     msg,
		flushed:     flushed,
	}
	select {
	case rt.outbound <- pkt:
	case <-rt.stopCh:
		return errors.New("plugin runtime stopped")
	}
	if flushed != nil {
		<-flushed
	}
	return nil
}

func (rt *pluginRuntime) sendNotification(method string, params any) error {
	note, err := NewRPCNotification(method, params)
	if err != nil {
		return err
	}
	return rt.enqueue(note, nil, false)
}

func (rt *pluginRuntime) callHost(
	ctx context.Context,
	method string,
	params any,
	attachments []outboundAttachment,
) (json.RawMessage, *MessageAttachments, error) {
	rt.mu.Lock()
	reqID := rt.nextHostID
	rt.nextHostID++
	ch := make(chan pendingHostResult, 1)
	rt.pendingHost[reqID] = ch
	rt.mu.Unlock()

	for i := range attachments {
		attachments[i].msgID = reqID
	}
	req, err := NewRPCRequest(reqID, method, params)
	if err != nil {
		rt.mu.Lock()
		delete(rt.pendingHost, reqID)
		rt.mu.Unlock()
		return nil, nil, err
	}
	if err := rt.enqueue(req, attachments, false); err != nil {
		rt.mu.Lock()
		delete(rt.pendingHost, reqID)
		rt.mu.Unlock()
		return nil, nil, err
	}

	select {
	case res := <-ch:
		return res.result, res.attachments, res.err
	case <-ctx.Done():
		rt.mu.Lock()
		delete(rt.pendingHost, reqID)
		rt.mu.Unlock()
		rt.attachments.DiscardMessage(reqID)
		return nil, nil, ctx.Err()
	case <-rt.stopCh:
		rt.mu.Lock()
		delete(rt.pendingHost, reqID)
		rt.mu.Unlock()
		rt.attachments.DiscardMessage(reqID)
		return nil, nil, errors.New("plugin runtime stopped")
	}
}

func (rt *pluginRuntime) initCredits(ingestID uint64, initial uint32) {
	rt.creditMu.Lock()
	rt.credits[ingestID] += initial
	rt.creditCv.Broadcast()
	rt.creditMu.Unlock()
}

func (rt *pluginRuntime) addCredits(ingestID uint64, added uint32) {
	rt.creditMu.Lock()
	rt.credits[ingestID] += added
	rt.creditCv.Broadcast()
	rt.creditMu.Unlock()
}

func (rt *pluginRuntime) acquireCredit(ctx context.Context, ingestID uint64) error {
	stopAfter := context.AfterFunc(ctx, func() {
		rt.creditMu.Lock()
		rt.creditCv.Broadcast()
		rt.creditMu.Unlock()
	})
	defer stopAfter()

	rt.creditMu.Lock()
	defer rt.creditMu.Unlock()
	for rt.credits[ingestID] == 0 {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if rt.isStopped() {
			return context.Canceled
		}
		rt.creditCv.Wait()
	}
	rt.credits[ingestID]--
	return nil
}

func (rt *pluginRuntime) handleFrame(frame *Frame) bool {
	if frame.Kind == FrameKindBinaryAttachment {
		hdr, data, err := frame.DecodeAttachment()
		if err != nil {
			frame.Release()
			return false
		}
		res := frame.Reservation
		frame.Reservation = nil
		rt.attachments.Put(hdr.MsgID, hdr.AttachmentID, data, res)
		return false
	}

	msg, err := frame.DecodeJSONRPC()
	frame.Release()
	if err != nil {
		return false
	}

	if msg.Response != nil {
		rt.handleResponse(msg.Response)
		return false
	}
	if msg.Notification != nil {
		rt.handleNotification(msg.Notification)
		return false
	}
	if msg.Request != nil {
		return rt.handleRequest(msg.Request)
	}
	return false
}

func (rt *pluginRuntime) handleResponse(resp *RPCResponse) {
	numID, ok := resp.ID.AsUint64()
	var att *MessageAttachments
	if ok {
		att = rt.attachments.PopMessage(numID)
	} else {
		att = &MessageAttachments{}
	}

	rt.mu.Lock()
	ch, exists := rt.pendingHost[numID]
	if exists {
		delete(rt.pendingHost, numID)
	}
	rt.mu.Unlock()

	if !exists {
		att.Release()
		return
	}
	if resp.Error != nil {
		att.Release()
		ch <- pendingHostResult{err: resp.Error}
		return
	}
	ch <- pendingHostResult{result: resp.Result, attachments: att}
}

func (rt *pluginRuntime) handleNotification(note *RPCNotification) {
	switch note.Method {
	case MethodCancelRequest:
		var params CancelParams
		if err := json.Unmarshal(note.Params, &params); err == nil {
			rt.cancelRequest(params.RequestID)
		}
	case MethodSourceCredit:
		var params struct {
			IngestID uint64 `json:"ingest_id"`
			Credits  uint32 `json:"credits"`
		}
		if err := json.Unmarshal(note.Params, &params); err == nil {
			rt.addCredits(params.IngestID, params.Credits)
		}
	case MethodHostYieldAck:
		var params struct {
			Seq uint64 `json:"seq"`
		}
		if err := json.Unmarshal(note.Params, &params); err == nil {
			for {
				cur := rt.lastYieldAck.Load()
				if params.Seq <= cur || rt.lastYieldAck.CompareAndSwap(cur, params.Seq) {
					break
				}
			}
		}
	case MethodPluginHeartbeat:
		return
	}
}

func (rt *pluginRuntime) handleRequest(req *RPCRequest) bool {
	// Heartbeat is answered immediately on the reader goroutine so busy workers never block it.
	if req.Method == MethodPluginHeartbeat {
		resp, _ := NewRPCResponseOK(req.ID, map[string]bool{"ok": true})
		_ = rt.enqueue(resp, nil, false)
		return false
	}

	var att *MessageAttachments
	if numID, ok := req.ID.AsUint64(); ok {
		att = rt.attachments.PopMessage(numID)
	} else {
		att = &MessageAttachments{}
	}

	if req.Method == MethodPluginShutdown {
		att.Release()
		rt.cancelAllInflight()
		if rt.plugin.shutdownHandler != nil {
			if err := rt.plugin.shutdownHandler(context.Background(), rt.pctx); err != nil {
				_ = rt.enqueue(NewRPCResponseErr(req.ID, NewRPCError(CodeInternalError, err.Error())), nil, true)
				return true
			}
		}
		resp, _ := NewRPCResponseOK(req.ID, map[string]any{})
		_ = rt.enqueue(resp, nil, true)
		return true
	}

	if req.Method == MethodSourceIngest {
		var peek struct {
			IngestID     uint64 `json:"ingest_id"`
			CreditWindow uint32 `json:"credit_window"`
		}
		if err := json.Unmarshal(req.Params, &peek); err == nil {
			rt.initCredits(peek.IngestID, peek.CreditWindow)
		}
	}

	ctx, cancel := context.WithCancel(context.Background())
	key := req.ID.Key()
	numID, hasNum := req.ID.AsUint64()

	rt.mu.Lock()
	rt.activeCancel[key] = cancel
	if hasNum {
		rt.activeByNum[numID] = cancel
	}
	rt.mu.Unlock()

	rt.workers.Add(1)
	go func() {
		defer rt.workers.Done()
		defer att.Release()
		defer func() {
			cancel()
			rt.mu.Lock()
			delete(rt.activeCancel, key)
			if hasNum {
				delete(rt.activeByNum, numID)
			}
			rt.mu.Unlock()
		}()

		var jobID string
		if req.Method == MethodActionExecute {
			var peek struct {
				JobID string `json:"job_id"`
			}
			if err := json.Unmarshal(req.Params, &peek); err == nil && peek.JobID != "" {
				jobID = peek.JobID
				rt.mu.Lock()
				rt.actionJobs[jobID] = cancel
				rt.mu.Unlock()
				defer func() {
					rt.mu.Lock()
					delete(rt.actionJobs, jobID)
					rt.mu.Unlock()
				}()
			}
		}

		res, err := rt.dispatch(ctx, req, att)
		if err != nil {
			if errors.Is(err, context.Canceled) || ctx.Err() != nil {
				_ = rt.enqueue(NewRPCResponseErr(req.ID, NewRPCError(CodeCancelled, "request cancelled")), nil, false)
				return
			}
			var rpcErr *RPCError
			if errors.As(err, &rpcErr) {
				_ = rt.enqueue(NewRPCResponseErr(req.ID, rpcErr), nil, false)
				return
			}
			_ = rt.enqueue(NewRPCResponseErr(req.ID, NewRPCError(CodeInternalError, err.Error())), nil, false)
			return
		}
		if ctx.Err() != nil {
			_ = rt.enqueue(NewRPCResponseErr(req.ID, NewRPCError(CodeCancelled, "request cancelled")), nil, false)
			return
		}
		resp, marshalErr := NewRPCResponseOK(req.ID, res)
		if marshalErr != nil {
			_ = rt.enqueue(NewRPCResponseErr(req.ID, NewRPCError(CodeInternalError, marshalErr.Error())), nil, false)
			return
		}
		_ = rt.enqueue(resp, nil, false)
	}()
	return false
}

func (rt *pluginRuntime) dispatch(ctx context.Context, req *RPCRequest, att *MessageAttachments) (any, error) {
	switch req.Method {
	case MethodPluginHello:
		var params PluginHelloParams
		if len(req.Params) > 0 {
			if err := json.Unmarshal(req.Params, &params); err != nil {
				return nil, NewRPCError(CodeInvalidParams, err.Error())
			}
		}
		rt.plugin.mu.Lock()
		if params.PluginID != "" {
			rt.plugin.pluginID = params.PluginID
		}
		if params.Alias != "" {
			rt.plugin.alias = params.Alias
		}
		if params.DataDir != "" {
			rt.plugin.dataDir = params.DataDir
		}
		ver := rt.plugin.version
		cacheVer := rt.plugin.cacheVersion
		rt.plugin.mu.Unlock()

		caps := rt.plugin.DeclaredCapabilities()
		if caps == nil {
			caps = []string{}
		}
		return PluginHelloResult{
			ProtocolVersion: ProtocolVersion,
			PluginVersion:   ver,
			Capabilities:    caps,
			CacheVersion:    cacheVer,
		}, nil

	case MethodPluginConfigure:
		var params PluginConfigureParams
		if len(req.Params) > 0 {
			if err := json.Unmarshal(req.Params, &params); err != nil {
				return nil, NewRPCError(CodeInvalidParams, err.Error())
			}
		}
		if rt.plugin.configureHandler != nil {
			if err := rt.plugin.configureHandler(ctx, rt.pctx, &params); err != nil {
				return nil, err
			}
		}
		return map[string]any{}, nil

	case MethodPluginHealth:
		if rt.plugin.healthHandler != nil {
			return rt.plugin.healthHandler(ctx, rt.pctx)
		}
		return &PluginHealthResult{OK: true}, nil

	case MethodEnrichBatch:
		var params EnrichBatchParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		params.Attachments = att
		for i := range params.Items {
			params.Items[i].RequestID = params.RequestID
		}
		handler, ok := rt.plugin.enrichers[params.EnricherID]
		if !ok && len(rt.plugin.enrichers) == 1 {
			for _, only := range rt.plugin.enrichers {
				handler = only
				ok = true
			}
		}
		if !ok {
			return nil, NewRPCError(CodeMethodNotFound, fmt.Sprintf("unknown enricher_id: %s", params.EnricherID))
		}
		res, err := handler(ctx, rt.pctx, &params)
		if err != nil {
			return nil, err
		}
		if res == nil {
			res = &EnrichBatchResult{}
		}
		if res.Results == nil {
			res.Results = []EnrichItemOutput{}
		}
		return res, nil

	case MethodLayoutProject:
		var params LayoutProjectParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		params.Attachments = att
		reg, ok := rt.plugin.layouts[params.LayoutID]
		if !ok && len(rt.plugin.layouts) == 1 {
			for _, only := range rt.plugin.layouts {
				reg = only
				ok = true
			}
		}
		if !ok {
			return nil, NewRPCError(CodeMethodNotFound, fmt.Sprintf("unknown layout_id: %s", params.LayoutID))
		}
		res, err := reg.handler(ctx, rt.pctx, &params)
		if err != nil {
			return nil, err
		}
		if res == nil {
			res = &LayoutProjectResult{}
		}
		if res.Points == nil {
			res.Points = []LayoutPointOutput{}
		}
		if res.Stats == nil {
			res.Stats = []StatLine{}
		}
		if res.Sections == nil {
			res.Sections = []json.RawMessage{}
		}
		if res.ScoreAxis == "" {
			res.ScoreAxis = "z_override"
		}
		if res.LayoutHint == "" {
			res.LayoutHint = "standard"
		}
		return res, nil

	case MethodSourceSchema:
		if rt.plugin.sourceSchemaHandler != nil {
			return rt.plugin.sourceSchemaHandler(ctx, rt.pctx)
		}
		for _, src := range rt.plugin.sources {
			return &SourceSchema{
				PluginID: rt.pctx.PluginID(),
				Alias:    rt.pctx.Alias(),
				Label:    src.label,
				Widgets:  []any{},
			}, nil
		}
		return nil, NewRPCError(CodeMethodNotFound, "source.schema not implemented")

	case MethodSourceValidate:
		var params SourceValidateParams
		if len(req.Params) > 0 {
			if err := json.Unmarshal(req.Params, &params); err != nil {
				return nil, NewRPCError(CodeInvalidParams, err.Error())
			}
		}
		if rt.plugin.sourceValidateHandler == nil {
			return &SourceValidateResult{Valid: true}, nil
		}
		return rt.plugin.sourceValidateHandler(ctx, rt.pctx, &params)

	case MethodSourceIngest:
		var params SourceIngestParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		for _, src := range rt.plugin.sources {
			res, err := src.handler(ctx, rt.pctx, &params)
			if err != nil {
				return nil, err
			}
			if res == nil {
				return map[string]any{}, nil
			}
			return res, nil
		}
		return nil, NewRPCError(CodeMethodNotFound, "source.ingest not implemented")

	case MethodMediaResolveStream:
		if rt.plugin.mediaResolveStreamHandler == nil {
			return nil, NewRPCError(CodeMethodNotFound, "media.resolve_stream not implemented")
		}
		var params MediaResolveStreamParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		return rt.plugin.mediaResolveStreamHandler(ctx, rt.pctx, &params)

	case MethodMediaDownload:
		if rt.plugin.mediaDownloadHandler == nil {
			return nil, NewRPCError(CodeMethodNotFound, "media.download not implemented")
		}
		var params MediaDownloadParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		return rt.plugin.mediaDownloadHandler(ctx, rt.pctx, &params)

	case MethodMediaFetch:
		if rt.plugin.mediaFetchHandler == nil {
			return nil, NewRPCError(CodeMethodNotFound, "media.fetch not implemented")
		}
		var params MediaFetchParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		return rt.plugin.mediaFetchHandler(ctx, rt.pctx, &params)

	case MethodActionList:
		actions := make([]ActionDescriptor, 0, len(rt.plugin.actions))
		for _, reg := range rt.plugin.actions {
			desc := reg.desc
			if desc.PluginID == "" {
				desc.PluginID = rt.pctx.PluginID()
			}
			if desc.Kind == "" {
				desc.Kind = "action"
			}
			if desc.Scope == "" {
				desc.Scope = "single_billboard"
			}
			if desc.When == nil {
				desc.When = map[string]any{"op": "always"}
			}
			if desc.Effects == nil {
				desc.Effects = []string{}
			}
			actions = append(actions, desc)
		}
		return &ActionListResult{Actions: actions}, nil

	case MethodActionState:
		if rt.plugin.actionStateHandler == nil {
			return &ActionListResult{Actions: []ActionDescriptor{}}, nil
		}
		var params ActionStateParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		return rt.plugin.actionStateHandler(ctx, rt.pctx, &params)

	case MethodActionExecute:
		var params ActionExecuteParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		reg, ok := rt.plugin.actions[params.ActionID]
		if !ok {
			return nil, NewRPCError(CodeMethodNotFound, fmt.Sprintf("unknown action_id: %s", params.ActionID))
		}
		res, err := reg.handler(ctx, rt.pctx, &params)
		if err != nil {
			return nil, err
		}
		if res == nil {
			res = &ActionExecuteResult{}
		}
		if res.Effects == nil {
			res.Effects = []TypedEffect{}
		}
		return res, nil

	case MethodActionCancel:
		var params ActionCancelParams
		if err := json.Unmarshal(req.Params, &params); err != nil {
			return nil, NewRPCError(CodeInvalidParams, err.Error())
		}
		rt.mu.Lock()
		jobCancel := rt.actionJobs[params.JobID]
		rt.mu.Unlock()
		if jobCancel != nil {
			jobCancel()
		}
		if rt.plugin.actionCancelHandler != nil {
			if err := rt.plugin.actionCancelHandler(ctx, rt.pctx, &params); err != nil {
				return nil, err
			}
		}
		return map[string]any{}, nil

	default:
		if h, ok := rt.plugin.customMethods[req.Method]; ok {
			res, err := h(ctx, rt.pctx, req.Params, att)
			if err != nil {
				return nil, err
			}
			if res == nil {
				return map[string]any{}, nil
			}
			return res, nil
		}
		return nil, NewRPCError(CodeMethodNotFound, fmt.Sprintf("unknown method: %s", req.Method))
	}
}

func (rt *pluginRuntime) cancelRequest(target RPCID) {
	rt.mu.Lock()
	cancel := rt.activeCancel[target.Key()]
	if cancel == nil {
		if numID, ok := target.AsUint64(); ok {
			cancel = rt.activeByNum[numID]
		}
	}
	rt.mu.Unlock()
	if cancel != nil {
		cancel()
	}
}

func (rt *pluginRuntime) cancelAllInflight() {
	rt.mu.Lock()
	cancels := make([]context.CancelFunc, 0, len(rt.activeCancel))
	for _, fn := range rt.activeCancel {
		cancels = append(cancels, fn)
	}
	rt.mu.Unlock()
	for _, fn := range cancels {
		fn()
	}
}

func (rt *pluginRuntime) failPendingHostCalls(err error) {
	rt.mu.Lock()
	pending := rt.pendingHost
	rt.pendingHost = make(map[uint64]chan pendingHostResult)
	rt.mu.Unlock()
	for _, ch := range pending {
		select {
		case ch <- pendingHostResult{err: err}:
		default:
		}
	}
}
