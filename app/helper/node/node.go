// Package node: an embedded Tailscale node (tsnet) with a small local control API.
// See "Network helper" in ../../CONTRACT.md.
package node

import (
	"bytes"
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httputil"
	"net/netip"
	"net/url"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"tailscale.com/client/local"
	"tailscale.com/tailcfg"
	"tailscale.com/tsnet"
)

// Same ports on both ends: Moonlight takes them from what the host announces.
var (
	tcpPorts  = []int{57984, 57989, 57990, 58010}
	udpPorts  = []int{57998, 57999, 58000, 58002}
	agentPort = 57980
	webPort   = 57990 // the streaming server's settings page: owner only
)

type (
	dialFunc  func(ctx context.Context, network, addr string) (net.Conn, error)
	allowFunc func(remote net.Addr) bool
)

// ---- forwarding (plain net code, tested on loopback) ----

func forwardTCP(ln net.Listener, dial dialFunc, target string, allow allowFunc) {
	for {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		if allow != nil && !allow(c.RemoteAddr()) {
			c.Close()
			continue
		}
		go func() {
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			up, err := dial(ctx, "tcp", target)
			cancel()
			if err != nil {
				c.Close()
				return
			}
			done := make(chan struct{}, 2)
			pipe := func(dst, src net.Conn) { io.Copy(dst, src); done <- struct{}{} }
			go pipe(up, c)
			go pipe(c, up)
			<-done // either side closing ends the session
			c.Close()
			up.Close()
		}()
	}
}

// forwardUDP keeps one dialed socket per remote ip:port; replies go back to that remote.
// A session dies after `idle` without a reply. Returns when pc is closed.
func forwardUDP(pc net.PacketConn, dial dialFunc, target string, allow allowFunc, idle time.Duration) {
	var mu sync.Mutex
	sessions := map[string]net.Conn{}
	defer func() {
		mu.Lock()
		for _, c := range sessions {
			c.Close()
		}
		mu.Unlock()
	}()
	buf := make([]byte, 65535)
	for {
		n, remote, err := pc.ReadFrom(buf)
		if err != nil {
			return
		}
		if allow != nil && !allow(remote) {
			continue
		}
		key := remote.String()
		mu.Lock()
		c := sessions[key]
		if c == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			c, err = dial(ctx, "udp", target)
			cancel()
			if err != nil {
				mu.Unlock()
				continue
			}
			sessions[key] = c
			go func() {
				defer func() { mu.Lock(); delete(sessions, key); mu.Unlock(); c.Close() }()
				rb := make([]byte, 65535)
				for {
					c.SetReadDeadline(time.Now().Add(idle))
					m, err := c.Read(rb)
					if err != nil {
						return
					}
					pc.WriteTo(rb[:m], remote)
				}
			}()
		}
		mu.Unlock()
		c.Write(buf[:n])
	}
}

// ---- agent reverse proxy ----

// agentProxy forwards to target, replacing any caller-supplied X-Solinear-* headers. who gives the caller's
// login and device name ("" when unknown).
// keepAliveTransport keeps 8 idle connections per host: Go's default is 2, and the phone's pad sends 3 requests
// at once, so the rest would each open (and drop) a new connection.
func keepAliveTransport() *http.Transport {
	t := http.DefaultTransport.(*http.Transport).Clone()
	t.MaxIdleConnsPerHost = 8
	return t
}

func agentProxy(target *url.URL, secret string, who func(*http.Request) (string, string)) http.Handler {
	return &httputil.ReverseProxy{Transport: keepAliveTransport(), Rewrite: func(pr *httputil.ProxyRequest) {
		pr.SetURL(target)
		h := pr.Out.Header
		for k := range h {
			if strings.HasPrefix(http.CanonicalHeaderKey(k), "X-Solinear-") {
				delete(h, k)
			}
		}
		login, device := who(pr.In)
		h.Set("X-Solinear-Login", login)
		h.Set("X-Solinear-Device", device)
		h.Set("X-Solinear-Secret", secret)
	}}
}

// ---- control API ----

func requireToken(token string, next http.Handler) http.Handler {
	want := []byte("Bearer " + token)
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if subtle.ConstantTimeCompare([]byte(r.Header.Get("Authorization")), want) != 1 {
			writeJSON(w, 401, map[string]any{"error": "unauthorized"})
			return
		}
		next.ServeHTTP(w, r)
	})
}

func writeJSON(w http.ResponseWriter, code int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(code)
	json.NewEncoder(w).Encode(v)
}

// group is a set of listeners that are closed together.
type group struct{ cs []io.Closer }

func (g *group) add(c io.Closer) { g.cs = append(g.cs, c) }
func (g *group) close() {
	for _, c := range g.cs {
		c.Close()
	}
	g.cs = nil
}

type whoisEntry struct {
	login, device string
	at            time.Time
}

// Guest is a person on another Tailscale account the host owner let in. The host app decides what they may do;
// here they are only let through to the agent, and to the streaming ports while Admit is in the future.
type Guest struct {
	Login   string `json:"login"`
	Expires int64  `json:"expires"` // unix s; 0 = never
	Admit   int64  `json:"admit"`   // unix s: may reach the streaming ports until then; 0 = not now
}

// policy decides who may reach what on a host. Owner: everything. A listed guest: the agent, and the streaming
// ports (not the server's settings page) while admitted. Anyone else: nothing.
type policy struct {
	mu     sync.Mutex
	owner  string
	guests []Guest
}

func (p *policy) set(owner string, g []Guest) {
	p.mu.Lock()
	p.owner, p.guests = owner, g
	p.mu.Unlock()
}

func (p *policy) setGuests(g []Guest) {
	p.mu.Lock()
	p.guests = g
	p.mu.Unlock()
}

func (p *policy) guestList() []Guest {
	p.mu.Lock()
	defer p.mu.Unlock()
	return append([]Guest(nil), p.guests...)
}

func (p *policy) isOwner(login string) bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	return login != "" && strings.EqualFold(login, p.owner)
}

// guest is the live entry for login (listed, not expired), or nil.
func (p *policy) guest(login string, now time.Time) *Guest {
	p.mu.Lock()
	defer p.mu.Unlock()
	for i := range p.guests {
		g := p.guests[i]
		if login != "" && strings.EqualFold(g.Login, login) && (g.Expires == 0 || g.Expires > now.Unix()) {
			return &g
		}
	}
	return nil
}

func (p *policy) allowAgent(login string, now time.Time) bool {
	return p.isOwner(login) || p.guest(login, now) != nil
}

func (p *policy) allowStream(login string, now time.Time) bool {
	if p.isOwner(login) {
		return true
	}
	g := p.guest(login, now)
	return g != nil && g.Admit > now.Unix()
}

type app struct {
	srv *tsnet.Server
	lc  *local.Client
	hc  *http.Client // one for all peer calls: tsnet builds a new Transport per HTTPClient() call

	mu     sync.Mutex // guards host, client
	host   *group
	client *group

	whoisMu    sync.Mutex
	whoisCache map[string]whoisEntry

	pol policy
}

// loginOf returns the tailnet login of a remote ("ip:port" or ip), "" if unknown. Cached 60s per IP.
func (a *app) loginOf(remote string) string {
	l, _ := a.whoOf(remote)
	return l
}

// whoOf is loginOf plus the caller's device name.
func (a *app) whoOf(remote string) (string, string) {
	ip := remote
	if ap, err := netip.ParseAddrPort(remote); err == nil {
		ip = ap.Addr().String()
	}
	a.whoisMu.Lock()
	e, ok := a.whoisCache[ip]
	a.whoisMu.Unlock()
	if ok && time.Since(e.at) < time.Minute {
		return e.login, e.device
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	res, err := a.lc.WhoIs(ctx, ip)
	if err != nil || res.UserProfile == nil {
		return "", "" // not cached: retry next time
	}
	device := ""
	if res.Node != nil {
		device = shortName(res.Node.ComputedName, res.Node.Hostinfo.Hostname())
	}
	a.whoisMu.Lock()
	a.whoisCache[ip] = whoisEntry{res.UserProfile.LoginName, device, time.Now()}
	a.whoisMu.Unlock()
	return res.UserProfile.LoginName, device
}

// agentGate lets only the owner and listed guests reach the agent; the agent then decides by role.
func (a *app) agentGate(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !a.pol.allowAgent(a.loginOf(r.RemoteAddr), time.Now()) {
			writeJSON(w, 403, map[string]any{"error": "This device is signed in to a different account."})
			return
		}
		next.ServeHTTP(w, r)
	})
}

func plainDial(ctx context.Context, network, addr string) (net.Conn, error) {
	var d net.Dialer
	return d.DialContext(ctx, network, addr)
}

func (a *app) setHost(enabled bool, owner, agent, secret string) error {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.host != nil {
		a.host.close()
		a.host = nil
	}
	if !enabled {
		return nil
	}
	if owner == "" || agent == "" {
		return errors.New("owner and agent are required")
	}
	target, err := url.Parse("http://" + agent)
	if err != nil {
		return err
	}
	ip4, _ := a.srv.TailscaleIPs()
	if !ip4.IsValid() {
		return errors.New("not connected to the tailnet yet")
	}
	g := &group{}
	a.pol.set(owner, a.pol.guestList())
	ownerOnly := func(remote net.Addr) bool { return a.pol.isOwner(a.loginOf(remote.String())) }
	stream := func(remote net.Addr) bool { return a.pol.allowStream(a.loginOf(remote.String()), time.Now()) }
	fail := func(err error) error { g.close(); return err }
	for _, p := range tcpPorts {
		ln, err := a.srv.Listen("tcp", ":"+strconv.Itoa(p))
		if err != nil {
			return fail(err)
		}
		g.add(ln)
		allow := stream
		if p == webPort {
			allow = ownerOnly // the server's own settings page
		}
		go forwardTCP(ln, plainDial, "127.0.0.1:"+strconv.Itoa(p), allow)
	}
	for _, p := range udpPorts { // tsnet's ListenPacket needs a concrete tailnet IP, not ":port"
		pc, err := a.srv.ListenPacket("udp", net.JoinHostPort(ip4.String(), strconv.Itoa(p)))
		if err != nil {
			return fail(err)
		}
		g.add(pc)
		go forwardUDP(pc, plainDial, "127.0.0.1:"+strconv.Itoa(p), stream, 60*time.Second)
	}
	ln, err := a.srv.Listen("tcp", ":"+strconv.Itoa(agentPort))
	if err != nil {
		return fail(err)
	}
	hs := &http.Server{Handler: a.agentGate(agentProxy(target, secret, func(r *http.Request) (string, string) { return a.whoOf(r.RemoteAddr) }))}
	g.add(hs) // closes ln too
	go hs.Serve(ln)
	a.host = g
	return nil
}

func (a *app) connect(ip string) error {
	if _, err := netip.ParseAddr(ip); err != nil {
		return err
	}
	a.disconnect()
	a.mu.Lock()
	defer a.mu.Unlock()
	g := &group{}
	fail := func(err error) error { g.close(); return err }
	for _, p := range tcpPorts {
		ln, err := net.Listen("tcp", "[::1]:"+strconv.Itoa(p))
		if err != nil {
			return fail(err)
		}
		g.add(ln)
		go forwardTCP(ln, a.srv.Dial, net.JoinHostPort(ip, strconv.Itoa(p)), nil)
	}
	for _, p := range udpPorts {
		pc, err := net.ListenPacket("udp", "[::1]:"+strconv.Itoa(p))
		if err != nil {
			return fail(err)
		}
		g.add(pc)
		go forwardUDP(pc, a.srv.Dial, net.JoinHostPort(ip, strconv.Itoa(p)), nil, 60*time.Second)
	}
	a.client = g
	return nil
}

func (a *app) disconnect() {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.client != nil {
		a.client.close()
		a.client = nil
	}
}

func shortName(dns, host string) string {
	if n := strings.SplitN(strings.TrimSuffix(dns, "."), ".", 2)[0]; n != "" {
		return n
	}
	return host
}

func firstV4(ips []netip.Addr) string {
	for _, ip := range ips {
		if ip.Is4() {
			return ip.String()
		}
	}
	return ""
}

// relayName is the long DERP region name for a region code ("hkg" -> "Hong Kong"), or nil.
func (a *app) relayName(ctx context.Context, code string) any {
	if dm, err := a.lc.CurrentDERPMap(ctx); err == nil && code != "" {
		for _, r := range dm.Regions {
			if r.RegionCode == code && r.RegionName != "" {
				return r.RegionName
			}
		}
	}
	return nil
}

func (a *app) status(ctx context.Context) (map[string]any, error) {
	st, err := a.lc.Status(ctx)
	if err != nil {
		return nil, err
	}
	state := "Starting"
	switch st.BackendState {
	case "Running", "NeedsLogin":
		state = st.BackendState
	}
	var authURL, self any
	if st.AuthURL != "" {
		authURL = st.AuthURL
	}
	if s := st.Self; s != nil && state == "Running" {
		self = map[string]string{"name": shortName(s.DNSName, s.HostName), "ip": firstV4(s.TailscaleIPs), "login": st.User[s.UserID].LoginName}
	}
	type peer struct {
		Shared    bool   `json:"shared"`
		Owner     string `json:"owner,omitempty"`
		Name      string `json:"name"`
		IP        string `json:"ip"`
		Online    bool   `json:"online"`
		OS        string `json:"os"`
		Direct    bool   `json:"direct"`
		Relay     any    `json:"relay"`
		RelayName any    `json:"relay_name"`
	}
	peers := []peer{}
	for _, p := range st.Peer {
		if ip := firstV4(p.TailscaleIPs); ip != "" {
			pr := peer{Name: shortName(p.DNSName, p.HostName), IP: ip, Online: p.Online, OS: p.OS, Direct: p.CurAddr != ""}
			if st.Self != nil && p.UserID != st.Self.UserID { // another account's machine, shared into this one
				pr.Shared, pr.Owner = true, st.User[p.UserID].LoginName
			}
			if !pr.Direct && p.Relay != "" {
				pr.Relay, pr.RelayName = p.Relay, a.relayName(ctx, p.Relay)
			}
			peers = append(peers, pr)
		}
	}
	sort.Slice(peers, func(i, j int) bool { return peers[i].Name < peers[j].Name })
	return map[string]any{"state": state, "auth_url": authURL, "self": self, "peers": peers}, nil
}

func (a *app) routes() http.Handler {
	mux := http.NewServeMux()
	reply := func(w http.ResponseWriter, v any, err error) {
		if err != nil {
			writeJSON(w, 500, map[string]any{"error": err.Error()})
			return
		}
		writeJSON(w, 200, v)
	}
	decode := func(w http.ResponseWriter, r *http.Request, v any) bool {
		if json.NewDecoder(r.Body).Decode(v) != nil {
			writeJSON(w, 400, map[string]any{"error": "bad json"})
			return false
		}
		return true
	}
	mux.HandleFunc("GET /status", func(w http.ResponseWriter, r *http.Request) {
		v, err := a.status(r.Context())
		reply(w, v, err)
	})
	mux.HandleFunc("POST /login", func(w http.ResponseWriter, r *http.Request) {
		var authURL any
		st, err := a.lc.Status(r.Context())
		if err == nil && st.BackendState != "Running" {
			if st.AuthURL == "" { // after /logout tsnet won't start a login by itself
				err = a.lc.StartLoginInteractive(r.Context())
			}
			for i := 0; err == nil && i < 40; i++ { // up to ~10s for control to hand out a URL
				if st, err = a.lc.Status(r.Context()); err == nil && st.AuthURL != "" {
					authURL = st.AuthURL
					break
				}
				time.Sleep(250 * time.Millisecond)
			}
		}
		reply(w, map[string]any{"auth_url": authURL}, err)
	})
	mux.HandleFunc("POST /logout", func(w http.ResponseWriter, r *http.Request) {
		a.setHost(false, "", "", "")
		a.disconnect()
		reply(w, map[string]any{"ok": true}, a.lc.Logout(r.Context()))
	})
	mux.HandleFunc("GET /whois", func(w http.ResponseWriter, r *http.Request) {
		var login any
		if res, err := a.lc.WhoIs(r.Context(), r.URL.Query().Get("ip")); err == nil && res.UserProfile != nil {
			login = res.UserProfile.LoginName
		}
		writeJSON(w, 200, map[string]any{"login": login})
	})
	mux.HandleFunc("GET /ping", func(w http.ResponseWriter, r *http.Request) {
		ip, err := netip.ParseAddr(r.URL.Query().Get("ip"))
		if err != nil {
			writeJSON(w, 400, map[string]any{"error": "bad ip"})
			return
		}
		ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
		defer cancel()
		res, err := a.lc.Ping(ctx, ip, tailcfg.PingDisco)
		out := map[string]any{"direct": false, "ms": nil, "relay": nil, "relay_name": nil}
		if err == nil && res.Err == "" {
			out["direct"] = res.Endpoint != ""
			out["ms"] = res.LatencySeconds * 1000
			if res.Endpoint == "" && res.DERPRegionCode != "" {
				out["relay"], out["relay_name"] = res.DERPRegionCode, a.relayName(ctx, res.DERPRegionCode)
			}
		}
		writeJSON(w, 200, out)
	})
	mux.HandleFunc("POST /host", func(w http.ResponseWriter, r *http.Request) {
		var b struct {
			Enabled              bool
			Owner, Agent, Secret string
		}
		if decode(w, r, &b) {
			reply(w, map[string]any{"ok": true}, a.setHost(b.Enabled, b.Owner, b.Agent, b.Secret))
		}
	})
	// the host app's guest list: who from other accounts may reach this host (see policy)
	mux.HandleFunc("POST /guests", func(w http.ResponseWriter, r *http.Request) {
		var b struct{ Guests []Guest }
		if decode(w, r, &b) {
			a.pol.setGuests(b.Guests)
			writeJSON(w, 200, map[string]any{"ok": true})
		}
	})
	mux.HandleFunc("POST /connect", func(w http.ResponseWriter, r *http.Request) {
		var b struct{ IP string }
		if decode(w, r, &b) {
			reply(w, map[string]any{"ok": true}, a.connect(b.IP))
		}
	})
	mux.HandleFunc("POST /disconnect", func(w http.ResponseWriter, r *http.Request) {
		a.disconnect()
		writeJSON(w, 200, map[string]any{"ok": true})
	})
	// one datagram to a tailnet peer and its answer: Solinear Waker (waker/) on UDP 9
	mux.HandleFunc("POST /udp", func(w http.ResponseWriter, r *http.Request) {
		var b struct {
			IP   string
			Port int
			Data string
		}
		if !decode(w, r, &b) {
			return
		}
		ip, err := netip.ParseAddr(b.IP)
		if err != nil || b.Port <= 0 || b.Port > 65535 || len(b.Data) > 512 {
			writeJSON(w, 400, map[string]any{"error": "bad request"})
			return
		}
		ctx, cancel := context.WithTimeout(r.Context(), 25*time.Second)
		defer cancel()
		c, err := a.srv.Dial(ctx, "udp", net.JoinHostPort(ip.String(), strconv.Itoa(b.Port)))
		if err != nil {
			writeJSON(w, 502, map[string]any{"error": err.Error()})
			return
		}
		defer c.Close()
		buf := make([]byte, 512)
		// resend until it answers: the first packet may go while the WireGuard handshake is still on
		// up to ~18 s: a relayed path to a microcontroller can take seconds per round trip
		for try := 0; try < 6; try++ {
			c.Write([]byte(b.Data))
			c.SetReadDeadline(time.Now().Add(3 * time.Second))
			if n, err := c.Read(buf); err == nil {
				writeJSON(w, 200, map[string]any{"reply": string(buf[:n])})
				return
			}
		}
		writeJSON(w, 504, map[string]any{"error": "no answer"})
	})
	mux.HandleFunc("/peer/{ip}/agent/{path...}", func(w http.ResponseWriter, r *http.Request) {
		ip, err := netip.ParseAddr(r.PathValue("ip"))
		if err != nil {
			writeJSON(w, 400, map[string]any{"error": "bad ip"})
			return
		}
		u := "http://" + net.JoinHostPort(ip.String(), strconv.Itoa(agentPort)) + "/" + r.PathValue("path")
		if r.URL.RawQuery != "" {
			u += "?" + r.URL.RawQuery
		}
		ctx, cancel := context.WithTimeout(r.Context(), 75*time.Second) // a guest's first call waits up to 60 s for the owner
		defer cancel()
		// buffered, so the request carries a Content-Length: older (Python) agents ignore chunked bodies
		// 1 MB: a file chunk (files.rs) or clipboard text; past that refuse, never pass on a cut-off body
		body, err := io.ReadAll(io.LimitReader(r.Body, 1<<20+1))
		if err != nil {
			writeJSON(w, 400, map[string]any{"error": "bad body"})
			return
		}
		if len(body) > 1<<20 {
			writeJSON(w, 413, map[string]any{"error": "too large"})
			return
		}
		req, _ := http.NewRequestWithContext(ctx, r.Method, u, bytes.NewReader(body))
		if ct := r.Header.Get("Content-Type"); ct != "" {
			req.Header.Set("Content-Type", ct)
		}
		resp, err := a.hc.Do(req)
		if err != nil {
			writeJSON(w, 502, map[string]any{"error": err.Error()})
			return
		}
		defer resp.Body.Close()
		if ct := resp.Header.Get("Content-Type"); ct != "" {
			w.Header().Set("Content-Type", ct)
		}
		w.WriteHeader(resp.StatusCode)
		io.Copy(w, resp.Body)
	})
	return mux
}

// Options for Start. State and Token are required.
type Options struct {
	State, Hostname, Control, Token, LoginServer string
	Port                                         int
	Logf                                         func(format string, args ...any)
}

// Node is a running tailnet node with its control API listening on Addr.
type Node struct {
	Addr net.Addr
	a    *app
	ln   net.Listener
}

// Start brings up the tailnet node and serves the control API (Bearer Token) on Control.
func Start(o Options) (*Node, error) {
	if o.State == "" || o.Token == "" {
		return nil, errors.New("state and token are required")
	}
	srv := &tsnet.Server{Dir: o.State, Hostname: o.Hostname, ControlURL: o.LoginServer, Port: uint16(o.Port), Logf: o.Logf}
	if err := srv.Start(); err != nil {
		return nil, err
	}
	lc, err := srv.LocalClient()
	if err != nil {
		srv.Close()
		return nil, err
	}
	ln, err := net.Listen("tcp", o.Control)
	if err != nil {
		srv.Close()
		return nil, err
	}
	hc := srv.HTTPClient()
	hc.Transport.(*http.Transport).MaxIdleConnsPerHost = 8 // see keepAliveTransport
	a := &app{srv: srv, lc: lc, hc: hc, whoisCache: map[string]whoisEntry{}}
	go http.Serve(ln, requireToken(o.Token, a.routes()))
	return &Node{Addr: ln.Addr(), a: a, ln: ln}, nil
}

// Close stops hosting, forwarding, the control API and the node.
func (n *Node) Close() {
	n.ln.Close()
	n.a.setHost(false, "", "", "")
	n.a.disconnect()
	n.a.srv.Close()
}
