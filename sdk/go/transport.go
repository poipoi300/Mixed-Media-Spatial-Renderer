package spatialplugin

import (
	"errors"
	"fmt"
	"net"
	"os"
	"strconv"
	"strings"
	"time"
)

const (
	EnvPluginID    = "SPATIAL_PLUGIN_ID"
	EnvPluginAlias = "SPATIAL_PLUGIN_ALIAS"
	EnvPluginDir   = "SPATIAL_PLUGIN_DIR"
	EnvDataDir     = "SPATIAL_DATA_DIR"
	EnvHostFD      = "SPATIAL_HOST_FD"
	EnvHostAddr    = "SPATIAL_HOST_ADDR"
	EnvHostToken   = "SPATIAL_HOST_TOKEN"
)

// OpenHostTransport connects to spatial_host using SPATIAL_HOST_FD (Unix socketpair)
// or authenticated SPATIAL_HOST_ADDR + SPATIAL_HOST_TOKEN (loopback TCP).
// On TCP transport, plugin.auth is sent immediately before returning.
func OpenHostTransport() (net.Conn, error) {
	return OpenHostTransportWithEnv(os.Getenv)
}

// OpenHostTransportWithEnv is OpenHostTransport parameterized with an env lookup for tests.
func OpenHostTransportWithEnv(getenv func(string) string) (net.Conn, error) {
	if rawFD := strings.TrimSpace(getenv(EnvHostFD)); rawFD != "" {
		fd, err := strconv.Atoi(rawFD)
		if err != nil || fd < 0 {
			return nil, fmt.Errorf("invalid %s value %q", EnvHostFD, rawFD)
		}
		file := os.NewFile(uintptr(fd), "spatial-host-fd")
		if file == nil {
			return nil, fmt.Errorf("failed to wrap fd %d", fd)
		}
		conn, err := net.FileConn(file)
		_ = file.Close()
		if err != nil {
			return nil, fmt.Errorf("failed to open socket fd %d: %w", fd, err)
		}
		return conn, nil
	}

	if rawAddr := strings.TrimSpace(getenv(EnvHostAddr)); rawAddr != "" {
		token := getenv(EnvHostToken)
		if token == "" {
			return nil, fmt.Errorf("%s is set but %s is missing or empty", EnvHostAddr, EnvHostToken)
		}
		conn, err := net.DialTimeout("tcp", rawAddr, 10*time.Second)
		if err != nil {
			return nil, fmt.Errorf("failed to connect to %s: %w", rawAddr, err)
		}
		if tcpConn, ok := conn.(*net.TCPConn); ok {
			_ = tcpConn.SetNoDelay(true)
		}
		authNote, err := NewRPCNotification(MethodPluginAuth, map[string]string{"token": token})
		if err != nil {
			_ = conn.Close()
			return nil, err
		}
		if err := WriteJSONRPC(conn, authNote); err != nil {
			_ = conn.Close()
			return nil, fmt.Errorf("failed to send %s: %w", MethodPluginAuth, err)
		}
		return conn, nil
	}

	return nil, errors.New("no host transport configured: set SPATIAL_HOST_FD or SPATIAL_HOST_ADDR")
}
