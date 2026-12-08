package spatialplugin

import (
	"crypto/subtle"
	"encoding/binary"
	"fmt"
	"math"
	"sync"
)

// EncodeF32LE encodes float32 values as little-endian IEEE 754 bytes.
func EncodeF32LE(values []float32) []byte {
	out := make([]byte, len(values)*4)
	for i, v := range values {
		binary.LittleEndian.PutUint32(out[i*4:(i+1)*4], math.Float32bits(v))
	}
	return out
}

// DecodeF32LE decodes little-endian IEEE 754 f32 bytes into a float32 slice.
// Pass expectedLen < 0 to accept any length divisible by 4.
func DecodeF32LE(data []byte, expectedLen int) ([]float32, error) {
	if len(data)%4 != 0 {
		return nil, fmt.Errorf("f32 column byte length %d is not a multiple of 4", len(data))
	}
	count := len(data) / 4
	if expectedLen >= 0 && count != expectedLen {
		return nil, fmt.Errorf("f32 column length mismatch: got %d, expected %d", count, expectedLen)
	}
	out := make([]float32, count)
	for i := 0; i < count; i++ {
		out[i] = math.Float32frombits(binary.LittleEndian.Uint32(data[i*4 : (i+1)*4]))
	}
	return out, nil
}

// EncodeU32LE encodes uint32 values as little-endian bytes.
func EncodeU32LE(values []uint32) []byte {
	out := make([]byte, len(values)*4)
	for i, v := range values {
		binary.LittleEndian.PutUint32(out[i*4:(i+1)*4], v)
	}
	return out
}

// DecodeU32LE decodes little-endian u32 bytes into a uint32 slice.
// Pass expectedLen < 0 to accept any length divisible by 4.
func DecodeU32LE(data []byte, expectedLen int) ([]uint32, error) {
	if len(data)%4 != 0 {
		return nil, fmt.Errorf("u32 column byte length %d is not a multiple of 4", len(data))
	}
	count := len(data) / 4
	if expectedLen >= 0 && count != expectedLen {
		return nil, fmt.Errorf("u32 column length mismatch: got %d, expected %d", count, expectedLen)
	}
	out := make([]uint32, count)
	for i := 0; i < count; i++ {
		out[i] = binary.LittleEndian.Uint32(data[i*4 : (i+1)*4])
	}
	return out, nil
}

// ConstantTimeTokenEquals compares two auth tokens in constant time.
func ConstantTimeTokenEquals(expected, actual string) bool {
	return subtle.ConstantTimeCompare([]byte(expected), []byte(actual)) == 1
}

type storedAttachment struct {
	payload     []byte
	reservation *MemoryReservation
}

func (s *storedAttachment) release() {
	if s.reservation != nil {
		s.reservation.Release()
		s.reservation = nil
	}
}

// MessageAttachments holds the binary attachments delivered for one RPC message.
type MessageAttachments struct {
	entries map[uint32]*storedAttachment
}

// Get returns the raw attachment bytes for attachmentID.
func (m *MessageAttachments) Get(attachmentID uint32) ([]byte, bool) {
	if m == nil || m.entries == nil {
		return nil, false
	}
	entry, ok := m.entries[attachmentID]
	if !ok {
		return nil, false
	}
	return entry.payload, true
}

// DecodeF32 decodes attachmentID as a little-endian f32 column.
func (m *MessageAttachments) DecodeF32(attachmentID uint32, expectedLen int) ([]float32, error) {
	raw, ok := m.Get(attachmentID)
	if !ok {
		return nil, fmt.Errorf("missing binary attachment %d", attachmentID)
	}
	return DecodeF32LE(raw, expectedLen)
}

// DecodeF64 decodes attachmentID as a little-endian f64 column.
// Pass expectedLen < 0 to accept any length divisible by 8.
func (m *MessageAttachments) DecodeF64(attachmentID uint32, expectedLen int) ([]float64, error) {
	raw, ok := m.Get(attachmentID)
	if !ok {
		return nil, fmt.Errorf("missing binary attachment %d", attachmentID)
	}
	if len(raw)%8 != 0 {
		return nil, fmt.Errorf("f64 column byte length %d is not a multiple of 8", len(raw))
	}
	count := len(raw) / 8
	if expectedLen >= 0 && count != expectedLen {
		return nil, fmt.Errorf("f64 column length mismatch: got %d, expected %d", count, expectedLen)
	}
	out := make([]float64, count)
	for i := range out {
		out[i] = math.Float64frombits(binary.LittleEndian.Uint64(raw[i*8 : (i+1)*8]))
	}
	return out, nil
}

// DecodeU32 decodes attachmentID as a little-endian u32 column.
func (m *MessageAttachments) DecodeU32(attachmentID uint32, expectedLen int) ([]uint32, error) {
	raw, ok := m.Get(attachmentID)
	if !ok {
		return nil, fmt.Errorf("missing binary attachment %d", attachmentID)
	}
	return DecodeU32LE(raw, expectedLen)
}

// Release releases all memory reservations held by this message's attachments.
func (m *MessageAttachments) Release() {
	if m == nil {
		return
	}
	for _, entry := range m.entries {
		entry.release()
	}
	m.entries = nil
}

// AttachmentMap buffers incoming binary attachments by (msg_id, attachment_id).
type AttachmentMap struct {
	mu    sync.Mutex
	byMsg map[uint64]map[uint32]*storedAttachment
}

// NewAttachmentMap constructs an empty AttachmentMap.
func NewAttachmentMap() *AttachmentMap {
	return &AttachmentMap{
		byMsg: make(map[uint64]map[uint32]*storedAttachment),
	}
}

// Put inserts or replaces an attachment for (msgID, attachmentID).
func (a *AttachmentMap) Put(msgID uint64, attachmentID uint32, payload []byte, res *MemoryReservation) {
	a.mu.Lock()
	defer a.mu.Unlock()
	bucket, ok := a.byMsg[msgID]
	if !ok {
		bucket = make(map[uint32]*storedAttachment)
		a.byMsg[msgID] = bucket
	}
	if prev, exists := bucket[attachmentID]; exists {
		prev.release()
	}
	bucket[attachmentID] = &storedAttachment{payload: payload, reservation: res}
}

// PopMessage removes and returns all attachments queued for msgID.
func (a *AttachmentMap) PopMessage(msgID uint64) *MessageAttachments {
	a.mu.Lock()
	bucket := a.byMsg[msgID]
	delete(a.byMsg, msgID)
	a.mu.Unlock()
	return &MessageAttachments{entries: bucket}
}

// DiscardMessage drops all queued attachments for msgID and releases their reservations.
func (a *AttachmentMap) DiscardMessage(msgID uint64) int {
	a.mu.Lock()
	bucket := a.byMsg[msgID]
	delete(a.byMsg, msgID)
	a.mu.Unlock()
	for _, entry := range bucket {
		entry.release()
	}
	return len(bucket)
}

// Clear drops every queued attachment and releases all reservations.
func (a *AttachmentMap) Clear() {
	a.mu.Lock()
	all := a.byMsg
	a.byMsg = make(map[uint64]map[uint32]*storedAttachment)
	a.mu.Unlock()
	for _, bucket := range all {
		for _, entry := range bucket {
			entry.release()
		}
	}
}
