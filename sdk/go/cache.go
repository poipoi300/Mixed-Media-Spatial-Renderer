package spatialplugin

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// ComputeCacheFingerprint returns a deterministic SHA-256 hex digest over JSON-encoded parts.
func ComputeCacheFingerprint(parts ...any) (string, error) {
	raw, err := json.Marshal(parts)
	if err != nil {
		return "", err
	}
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:]), nil
}

// CleanupOldCacheVersions removes direct entries inside cacheRoot whose names differ
// from currentVersion. Symlinks are unlinked without traversing outside cacheRoot.
func CleanupOldCacheVersions(cacheRoot, currentVersion string) (int, error) {
	if currentVersion == "" || currentVersion == "." || currentVersion == ".." ||
		strings.ContainsAny(currentVersion, `/\`) {
		return 0, fmt.Errorf("invalid currentVersion %q", currentVersion)
	}
	entries, err := os.ReadDir(cacheRoot)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return 0, nil
		}
		return 0, err
	}
	removed := 0
	for _, entry := range entries {
		if entry.Name() == currentVersion {
			continue
		}
		target := filepath.Join(cacheRoot, entry.Name())
		info, lstatErr := os.Lstat(target)
		if lstatErr != nil {
			return removed, lstatErr
		}
		if info.Mode()&os.ModeSymlink != 0 || !info.IsDir() {
			if err := os.Remove(target); err != nil {
				return removed, err
			}
		} else {
			if err := os.RemoveAll(target); err != nil {
				return removed, err
			}
		}
		removed++
	}
	return removed, nil
}
