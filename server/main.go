// Remora's short-lived invitation directory. The trusted nginx on this host
// terminates TLS and replaces X-Real-IP with the actual client address.
package main

import (
	"bytes"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/base64"
	"encoding/json"
	"io"
	"log"
	"mime"
	"net/http"
	"net/netip"
	"os"
	"strings"
	"sync"
	"time"
	"unicode/utf8"
)

const (
	listenAddress = "127.0.0.1:48953"
	alphabet      = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"
	lifetime      = 120 * time.Second
	maxBody       = 512
	maxActive     = 4096
	maxSources    = 8192
	createLimit   = 6   // per source per minute
	claimLimit    = 24  // includes unknown codes and malformed requests
	checkLimit    = 180 // nine owners behind one address polling every three seconds
)

// Exclude special-purpose IPv4 blocks in addition to local, multicast and
// private addresses. Even globally reachable service anycasts aren't peers.
// https://www.iana.org/assignments/iana-ipv4-special-registry/
var special = [...]netip.Prefix{
	netip.MustParsePrefix("0.0.0.0/8"),
	netip.MustParsePrefix("100.64.0.0/10"),
	netip.MustParsePrefix("192.0.0.0/24"),
	netip.MustParsePrefix("192.0.2.0/24"),
	netip.MustParsePrefix("192.31.196.0/24"),
	netip.MustParsePrefix("192.52.193.0/24"),
	netip.MustParsePrefix("192.88.99.0/24"),
	netip.MustParsePrefix("192.175.48.0/24"),
	netip.MustParsePrefix("198.18.0.0/15"),
	netip.MustParsePrefix("198.51.100.0/24"),
	netip.MustParsePrefix("203.0.113.0/24"),
	netip.MustParsePrefix("240.0.0.0/4"),
}

func publicIPv4(ip netip.Addr) bool {
	if !ip.Is4() || !ip.IsGlobalUnicast() || ip.IsPrivate() {
		return false
	}
	for _, block := range special {
		if block.Contains(ip) {
			return false
		}
	}
	return true
}

func newID() string {
	var code [8]byte
	rand.Read(code[:])
	// All 32 symbols have exactly eight possible byte values.
	for i, b := range code {
		code[i] = alphabet[b&31]
	}
	return "RM-" + string(code[:4]) + "-" + string(code[4:])
}

func validID(id string) bool {
	if len(id) != 12 || !strings.HasPrefix(id, "RM-") || id[7] != '-' {
		return false
	}
	for i := 3; i < len(id); i++ {
		if i != 7 && strings.IndexByte(alphabet, id[i]) < 0 {
			return false
		}
	}
	return true
}

func secret() string {
	var b [32]byte
	rand.Read(b[:])
	return base64.RawURLEncoding.EncodeToString(b[:])
}

type invitation struct {
	address netip.Addr
	ticket  string
	owner   [32]byte // hash only, never returned by a lookup
	expires time.Time
}

func (entry invitation) ownedBy(owner string) bool {
	digest := sha256.Sum256([]byte(owner))
	return subtle.ConstantTimeCompare(digest[:], entry.owner[:]) == 1
}

type budget struct {
	reset                   time.Time
	creates, claims, checks int
}

type directory struct {
	mu      sync.Mutex
	now     func() time.Time
	active  map[string]invitation
	sources map[netip.Addr]budget
}

func newDirectory() *directory {
	return &directory{
		now:     time.Now,
		active:  make(map[string]invitation),
		sources: make(map[netip.Addr]budget),
	}
}

// Also discard expired addresses and keys while the service is idle.
func (d *directory) sweep() {
	d.mu.Lock()
	defer d.mu.Unlock()
	now := d.now()
	for id, entry := range d.active {
		if !now.Before(entry.expires) {
			delete(d.active, id)
		}
	}
	for ip, b := range d.sources {
		if !now.Before(b.reset) {
			delete(d.sources, ip)
		}
	}
}

// A host checking its code never spends the network's guest lookup budget.
// Revocation stays available even if a shared network exhausts its budgets.
func (d *directory) admit(ip netip.Addr, path string) int {
	if path == "/v1/revoke" {
		return 0
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	now := d.now()
	b, known := d.sources[ip]
	if !known && len(d.sources) >= maxSources {
		return http.StatusServiceUnavailable
	}
	if !now.Before(b.reset) {
		b = budget{reset: now.Add(time.Minute)}
	}
	switch path {
	case "/v1/create":
		if b.creates >= createLimit {
			return http.StatusTooManyRequests
		}
		b.creates++
	case "/v1/claim":
		if b.claims >= claimLimit {
			return http.StatusTooManyRequests
		}
		b.claims++
	case "/v1/check":
		if b.checks >= checkLimit {
			return http.StatusTooManyRequests
		}
		b.checks++
	}
	d.sources[ip] = b
	return 0
}

type created struct {
	ID     string `json:"id"`
	Owner  string `json:"owner"`
	Ticket string `json:"ticket"`
	TTL    int    `json:"ttl"`
}

type claimed struct {
	Address string `json:"address"`
	Ticket  string `json:"ticket"`
}

func (d *directory) create(ip netip.Addr) (created, bool) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if len(d.active) >= maxActive {
		return created{}, false
	}
	id := newID()
	for _, exists := d.active[id]; exists; _, exists = d.active[id] {
		id = newID()
	}
	result := created{id, secret(), secret(), int(lifetime / time.Second)}
	d.active[id] = invitation{
		address: ip,
		ticket:  result.Ticket,
		owner:   sha256.Sum256([]byte(result.Owner)),
		expires: d.now().Add(lifetime),
	}
	return result, true
}

// The check and removal share the lock. A lost HTTP response consumes the code.
func (d *directory) claim(id string) (claimed, bool) {
	d.mu.Lock()
	defer d.mu.Unlock()
	entry, found := d.active[id]
	delete(d.active, id)
	if !found || !d.now().Before(entry.expires) {
		return claimed{}, false
	}
	return claimed{entry.address.String(), entry.ticket}, true
}

// Observe the same state as claim and revoke without consuming or renewing it.
func (d *directory) check(id, owner string) bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	entry, found := d.active[id]
	return entry.ownedBy(owner) && found && d.now().Before(entry.expires)
}

func (d *directory) revoke(id, owner string) {
	d.mu.Lock()
	defer d.mu.Unlock()
	entry, found := d.active[id]
	if entry.ownedBy(owner) && found {
		delete(d.active, id)
	}
}

// Only a single, flat JSON object of distinct, case-sensitive string fields
// is accepted. No target address, port, user metadata or nested objects.
func fields(body []byte) (map[string]string, bool) {
	if !utf8.Valid(body) {
		return nil, false
	}
	decoder := json.NewDecoder(bytes.NewReader(body))
	if t, err := decoder.Token(); err != nil || t != json.Delim('{') {
		return nil, false
	}
	values := make(map[string]string, 2)
	for decoder.More() {
		key, err := decoder.Token()
		if err != nil || (key != "id" && key != "owner") {
			return nil, false
		}
		name := key.(string)
		if _, seen := values[name]; seen {
			return nil, false
		}
		value, err := decoder.Token()
		s, ok := value.(string)
		if err != nil || !ok {
			return nil, false
		}
		values[name] = s
	}
	if t, err := decoder.Token(); err != nil || t != json.Delim('}') {
		return nil, false
	}
	_, err := decoder.Token()
	return values, err == io.EOF
}

func reply(w http.ResponseWriter, data any) {
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(data)
}

func (d *directory) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Cache-Control", "no-store")
	w.Header().Set("X-Content-Type-Options", "nosniff")
	peer, err := netip.ParseAddrPort(r.RemoteAddr)
	if err != nil || !peer.Addr().IsLoopback() {
		w.WriteHeader(http.StatusForbidden)
		return
	}
	path := r.URL.Path
	if r.URL.RawQuery != "" || r.URL.ForceQuery || r.URL.EscapedPath() != path {
		w.WriteHeader(http.StatusNotFound)
		return
	}
	var required int
	switch path {
	case "/v1/healthz":
		if r.Method != http.MethodGet {
			w.Header().Set("Allow", "GET")
			w.WriteHeader(http.StatusMethodNotAllowed)
			return
		}
		reply(w, map[string]bool{"ok": true})
		return
	case "/v1/create":
		required = 0
	case "/v1/claim":
		required = 1
	case "/v1/check", "/v1/revoke":
		required = 2
	default:
		w.WriteHeader(http.StatusNotFound)
		return
	}
	if r.Method != http.MethodPost {
		w.Header().Set("Allow", "POST")
		w.WriteHeader(http.StatusMethodNotAllowed)
		return
	}
	ip, err := netip.ParseAddr(r.Header.Get("X-Real-IP"))
	if err != nil || len(r.Header.Values("X-Real-IP")) != 1 || !publicIPv4(ip) {
		w.WriteHeader(http.StatusForbidden)
		return
	}
	if code := d.admit(ip, path); code != 0 {
		w.WriteHeader(code)
		return
	}
	media, _, err := mime.ParseMediaType(r.Header.Get("Content-Type"))
	if err != nil || media != "application/json" || len(r.Header.Values("Content-Type")) != 1 ||
		len(r.Header.Values("Content-Encoding")) != 0 {
		w.WriteHeader(http.StatusUnsupportedMediaType)
		return
	}
	if r.ContentLength > maxBody {
		w.WriteHeader(http.StatusRequestEntityTooLarge)
		return
	}
	r.Body = http.MaxBytesReader(w, r.Body, maxBody)
	body, err := io.ReadAll(r.Body)
	if _, tooLarge := err.(*http.MaxBytesError); tooLarge {
		w.WriteHeader(http.StatusRequestEntityTooLarge)
		return
	}
	data, ok := fields(body)
	if err != nil || !ok || len(data) != required || (required > 0 && !validID(data["id"])) {
		w.WriteHeader(http.StatusBadRequest)
		return
	}
	switch path {
	case "/v1/create":
		response, ok := d.create(ip)
		if !ok {
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		reply(w, response)
	case "/v1/claim":
		response, ok := d.claim(data["id"])
		if !ok {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		reply(w, response)
	case "/v1/check":
		if !d.check(data["id"], data["owner"]) {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		w.WriteHeader(http.StatusNoContent)
	case "/v1/revoke":
		d.revoke(data["id"], data["owner"])
		w.WriteHeader(http.StatusNoContent)
	}
}

func main() {
	d := newDirectory()
	go func() {
		for range time.Tick(time.Second) {
			d.sweep()
		}
	}()
	s := &http.Server{
		Addr: listenAddress, Handler: d,
		ReadHeaderTimeout: 2 * time.Second,
		ReadTimeout:       5 * time.Second,
		WriteTimeout:      5 * time.Second,
		IdleTimeout:       15 * time.Second,
		MaxHeaderBytes:    8192,
		ErrorLog:          log.New(io.Discard, "", 0),
	}
	if err := s.ListenAndServe(); err != nil {
		os.Exit(1)
	}
}
