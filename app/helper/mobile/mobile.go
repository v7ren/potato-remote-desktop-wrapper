// Package mobile runs the network node inside an app (Android, via gomobile bind). The app talks to it over
// the same localhost control API as the desktop: see "Network helper" in ../../CONTRACT.md.
package mobile

import (
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"log"
	"net"
	"os"
	"sync"

	"solinear-net/node"
)

var (
	mu      sync.Mutex
	running *node.Node
	token   string
)

// Start brings the node up (state in stateDir) once per process and returns "<control port> <token>".
// Calling it again returns the running node's.
func Start(stateDir, hostname string) (string, error) {
	mu.Lock()
	defer mu.Unlock()
	if running == nil {
		b := make([]byte, 16)
		rand.Read(b)
		t := hex.EncodeToString(b)
		// an app has no HOME, cache dir or TMPDIR, and Tailscale's logger panics without a dir: use ours
		if err := os.MkdirAll(stateDir, 0o700); err != nil {
			return "", err
		}
		os.Setenv("TS_LOGS_DIR", stateDir)
		// Port 0: tsnet picks a free UDP port (a phone never hosts)
		n, err := node.Start(node.Options{State: stateDir, Hostname: hostname, Control: "127.0.0.1:0", Token: t, Logf: log.Printf})
		if err != nil {
			return "", err
		}
		running, token = n, t
	}
	return fmt.Sprintf("%d %s", running.Addr.(*net.TCPAddr).Port, token), nil
}

// Stop shuts the node down (the next Start brings it up again).
func Stop() {
	mu.Lock()
	defer mu.Unlock()
	if running != nil {
		running.Close()
		running = nil
	}
}
