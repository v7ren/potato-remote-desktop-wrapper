// solinear-net: an embedded Tailscale node (tsnet) with a small local control API.
// See "Network helper" in ../CONTRACT.md. The code is in ./node (shared with the Android library in ./mobile).
package main

import (
	"flag"
	"fmt"
	"io"
	"log"
	"os"

	"solinear-net/node"
)

func main() {
	state := flag.String("state", "", "tsnet state dir")
	hostname := flag.String("hostname", "solinear", "tailnet hostname")
	control := flag.String("control", "127.0.0.1:0", "local control API address")
	token := flag.String("token", "", "bearer token for the control API")
	loginServer := flag.String("login-server", "", "alternative control server (Headscale)")
	port := flag.Int("port", 41643, "tsnet UDP port")
	flag.Parse()
	log.SetOutput(os.Stderr)
	if *state == "" || *token == "" {
		log.Fatal("--state and --token are required")
	}
	n, err := node.Start(node.Options{State: *state, Hostname: *hostname, Control: *control, Token: *token,
		LoginServer: *loginServer, Port: *port, Logf: log.Printf})
	if err != nil {
		log.Fatal(err)
	}
	fmt.Fprintf(os.Stderr, "solinear-net: control API on %s\n", n.Addr)
	io.Copy(io.Discard, os.Stdin) // parent gone -> stdin closes
	n.Close()
}
