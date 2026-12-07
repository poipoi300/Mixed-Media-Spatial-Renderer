package spatialplugin

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"math"
	"os"
	"path/filepath"
	"testing"
)

func TestRoundTripsInterleavedJSONRPCAndBinaryAttachments(t *testing.T) {
	var wire bytes.Buffer
	req, err := NewRPCRequest(42, MethodLayoutProject, map[string]int{"limit": 100})
	if err != nil {
		t.Fatal(err)
	}
	hb, err := NewRPCNotification(MethodPluginHeartbeat, map[string]any{})
	if err != nil {
		t.Fatal(err)
	}
	if err := WriteJSONRPC(&wire, req); err != nil {
		t.Fatal(err)
	}
	if err := WriteJSONRPC(&wire, hb); err != nil {
		t.Fatal(err)
	}
	if err := WriteBinaryAttachment(&wire, 42, 7, []byte{1, 2, 3, 4, 5}); err != nil {
		t.Fatal(err)
	}

	budget := NewMemoryBudget(1024)
	r := bytes.NewReader(wire.Bytes())

	f1, err := ReadFrame(r, budget)
	if err != nil {
		t.Fatal(err)
	}
	if f1.Kind != FrameKindJSONRPC {
		t.Fatalf("expected JSON-RPC frame, got %v", f1.Kind)
	}
	m1, err := f1.DecodeJSONRPC()
	if err != nil || m1.Request == nil || m1.Request.Method != MethodLayoutProject {
		t.Fatalf("unexpected decoded request: %+v err=%v", m1, err)
	}

	f2, err := ReadFrame(r, budget)
	if err != nil {
		t.Fatal(err)
	}
	m2, err := f2.DecodeJSONRPC()
	if err != nil || m2.Notification == nil || m2.Notification.Method != MethodPluginHeartbeat {
		t.Fatalf("unexpected decoded notification: %+v err=%v", m2, err)
	}

	f3, err := ReadFrame(r, budget)
	if err != nil {
		t.Fatal(err)
	}
	hdr, data, err := f3.DecodeAttachment()
	if err != nil {
		t.Fatal(err)
	}
	if hdr != (BinaryAttachmentHeader{MsgID: 42, AttachmentID: 7}) {
		t.Fatalf("unexpected attachment header: %+v", hdr)
	}
	if !bytes.Equal(data, []byte{1, 2, 3, 4, 5}) {
		t.Fatalf("unexpected attachment payload: %x", data)
	}

	if budget.Used() == 0 {
		t.Fatalf("expected non-zero budget usage")
	}
	f1.Release()
	f2.Release()
	f3.Release()
	if budget.Used() != 0 {
		t.Fatalf("expected 0 budget usage after release, got %d", budget.Used())
	}
	if _, err := ReadFrame(r, budget); !errors.Is(err, io.EOF) {
		t.Fatalf("expected io.EOF, got %v", err)
	}
}

func TestOverBudgetAndUnknownKindFramesDrainedAndSynchronized(t *testing.T) {
	var wire bytes.Buffer
	if err := WriteFrame(&wire, FrameKindBinaryAttachment, bytes.Repeat([]byte{0xAB}, 128)); err != nil {
		t.Fatal(err)
	}
	// Unknown kind frame (99) with 6 bytes payload.
	var badHdr [5]byte
	binary.BigEndian.PutUint32(badHdr[0:4], 6)
	badHdr[4] = 99
	wire.Write(badHdr[:])
	wire.WriteString("abcdef")

	okNote, _ := NewRPCNotification(MethodPluginHeartbeat, map[string]bool{"ok": true})
	if err := WriteJSONRPC(&wire, okNote); err != nil {
		t.Fatal(err)
	}

	budget := NewMemoryBudget(96)
	r := bytes.NewReader(wire.Bytes())

	_, err := ReadFrame(r, budget)
	var budgetErr *BudgetExceededError
	if !errors.As(err, &budgetErr) || budgetErr.Len != 128 {
		t.Fatalf("expected BudgetExceededError(128), got %v", err)
	}
	if budget.Used() != 0 {
		t.Fatalf("expected 0 budget used, got %d", budget.Used())
	}

	_, err = ReadFrame(r, budget)
	var kindErr *UnknownKindError
	if !errors.As(err, &kindErr) || kindErr.Kind != 99 {
		t.Fatalf("expected UnknownKindError(99), got %v", err)
	}

	next, err := ReadFrame(r, budget)
	if err != nil {
		t.Fatalf("expected synchronized next frame, got %v", err)
	}
	defer next.Release()
	msg, err := next.DecodeJSONRPC()
	if err != nil || msg.Notification == nil || msg.Notification.Method != MethodPluginHeartbeat {
		t.Fatalf("unexpected synchronized message: %+v err=%v", msg, err)
	}
}

type syntheticOversizeReader struct {
	header   []byte
	zeroLeft int
	trailing []byte
}

func (s *syntheticOversizeReader) Read(p []byte) (int, error) {
	if len(s.header) > 0 {
		n := copy(p, s.header)
		s.header = s.header[n:]
		return n, nil
	}
	if s.zeroLeft > 0 {
		n := len(p)
		if n > s.zeroLeft {
			n = s.zeroLeft
		}
		clear(p[:n])
		s.zeroLeft -= n
		return n, nil
	}
	if len(s.trailing) > 0 {
		n := copy(p, s.trailing)
		s.trailing = s.trailing[n:]
		return n, nil
	}
	return 0, io.EOF
}

func TestOversizedFrameDrainedAndSynchronized(t *testing.T) {
	var trailing bytes.Buffer
	okNote, _ := NewRPCNotification(MethodPluginHeartbeat, map[string]bool{"after": true})
	_ = WriteJSONRPC(&trailing, okNote)

	var hdr [5]byte
	oversize := MaxFrameBytes + 32
	binary.BigEndian.PutUint32(hdr[0:4], uint32(oversize))
	hdr[4] = byte(FrameKindJSONRPC)

	r := &syntheticOversizeReader{
		header:   hdr[:],
		zeroLeft: oversize,
		trailing: trailing.Bytes(),
	}
	_, err := ReadFrame(r, nil)
	var tooLarge *FrameTooLargeError
	if !errors.As(err, &tooLarge) || tooLarge.Len != uint64(oversize) {
		t.Fatalf("expected FrameTooLargeError, got %v", err)
	}

	next, err := ReadFrame(r, nil)
	if err != nil {
		t.Fatalf("expected synchronized trailing frame, got %v", err)
	}
	msg, err := next.DecodeJSONRPC()
	if err != nil || msg.Notification == nil || msg.Notification.Method != MethodPluginHeartbeat {
		t.Fatalf("unexpected trailing message: %+v err=%v", msg, err)
	}
}

func TestBinaryColumnsAndProtocolSerialization(t *testing.T) {
	f32Bytes := EncodeF32LE([]float32{1.5, float32(math.NaN()), -2.25})
	decodedF32, err := DecodeF32LE(f32Bytes, 3)
	if err != nil {
		t.Fatal(err)
	}
	if decodedF32[0] != 1.5 || !math.IsNaN(float64(decodedF32[1])) || decodedF32[2] != -2.25 {
		t.Fatalf("unexpected decoded f32: %v", decodedF32)
	}

	u32Bytes := EncodeU32LE([]uint32{0, 2, 1})
	decodedU32, err := DecodeU32LE(u32Bytes, 3)
	if err != nil || decodedU32[0] != 0 || decodedU32[1] != 2 || decodedU32[2] != 1 {
		t.Fatalf("unexpected decoded u32: %v err=%v", decodedU32, err)
	}

	item := EnrichBatchItem{
		ItemID:    7,
		ItemKey:   "file:/a.jpg",
		ItemRev:   1,
		Gen:       "g1",
		RequestID: 99,
	}
	doneBytes, err := json.Marshal(item.Result(EnrichResultOptions{
		Attributes: map[string]any{"model": "Cam"},
	}))
	if err != nil {
		t.Fatal(err)
	}
	if bytes.Contains(doneBytes, []byte(`"state"`)) {
		t.Fatalf("expected done state to be omitted, got %s", string(doneBytes))
	}

	naBytes, err := json.Marshal(item.NotApplicableResult("no EXIF"))
	if err != nil {
		t.Fatal(err)
	}
	var naMap map[string]any
	if err := json.Unmarshal(naBytes, &naMap); err != nil {
		t.Fatal(err)
	}
	st, _ := naMap["state"].(map[string]any)
	if st["state"] != "n/a" || st["reason"] != "no EXIF" {
		t.Fatalf("unexpected n/a state: %s", string(naBytes))
	}
}

func TestCleanupOldCacheVersionsAndTokenEquals(t *testing.T) {
	root := t.TempDir()
	cacheRoot := filepath.Join(root, "cache")
	if err := os.MkdirAll(filepath.Join(cacheRoot, "v1"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cacheRoot, "v1", "old.bin"), []byte("old"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(cacheRoot, "v2"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cacheRoot, "v2", "cur.bin"), []byte("cur"), 0o644); err != nil {
		t.Fatal(err)
	}
	outside := filepath.Join(root, "outside")
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	keepFile := filepath.Join(outside, "keep.txt")
	if err := os.WriteFile(keepFile, []byte("safe"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(cacheRoot, "stale-link")); err != nil {
		t.Fatal(err)
	}

	removed, err := CleanupOldCacheVersions(cacheRoot, "v2")
	if err != nil {
		t.Fatal(err)
	}
	if removed != 2 {
		t.Fatalf("expected 2 removed entries, got %d", removed)
	}
	if _, err := os.Stat(filepath.Join(cacheRoot, "v2", "cur.bin")); err != nil {
		t.Fatalf("expected current cache preserved: %v", err)
	}
	if _, err := os.Stat(keepFile); err != nil {
		t.Fatalf("expected symlink target untouched: %v", err)
	}

	if !ConstantTimeTokenEquals("abc", "abc") || ConstantTimeTokenEquals("abc", "abd") {
		t.Fatal("ConstantTimeTokenEquals mismatch")
	}
}
