package main

import (
	"bytes"
	"crypto/ed25519"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/binary"
	"fmt"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strings"
	"testing"
	"time"
)

var (
	hostPath  = netip.MustParseAddrPort(hostIP + ":34321")
	guestPath = netip.MustParseAddrPort(viewerIP + ":60123")
)

func probeRequest() []byte {
	packet := make([]byte, 64)
	copy(packet, "RMU1")
	rand.Read(packet[4:20])
	return packet
}

func proof(t *testing.T, d *directory, from netip.AddrPort) string {
	t.Helper()
	packet, ok := d.udp.probe(probeRequest(), from, d.now())
	if !ok {
		t.Fatal("expected discovery response")
	}
	return base64.RawURLEncoding.EncodeToString(packet[:])
}

func testCert(t *testing.T) string {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	template := &x509.Certificate{
		SerialNumber: big.NewInt(1), DNSNames: []string{"remora.invalid"},
		NotBefore: time.Now().Add(-time.Minute), NotAfter: time.Now().Add(time.Hour),
	}
	der, err := x509.CreateCertificate(rand.Reader, template, template, pub, priv)
	if err != nil {
		t.Fatal(err)
	}
	return base64.RawURLEncoding.EncodeToString(der)
}

func directHost(t *testing.T, d *directory, cert string) created {
	t.Helper()
	body := fmt.Sprintf(`{"proof":%q,"cert":%q}`, proof(t, d, hostPath), cert)
	return decode[created](t, run(d, request("create-direct", hostIP, body)))
}

func directClaim(id, proof string) *http.Request {
	return request("claim-direct", viewerIP, fmt.Sprintf(`{"id":%q,"proof":%q}`, id, proof))
}

func peerRequest(c created) *http.Request {
	return request("peer", hostIP, fmt.Sprintf(`{"id":%q,"owner":%q}`, c.ID, c.Owner))
}

func TestProbeFormat(t *testing.T) {
	d := newDirectory()
	const stamp = 0x0123456789ab
	now := time.UnixMilli(stamp)
	query := probeRequest()
	for _, from := range []netip.AddrPort{
		netip.AddrPortFrom(hostPath.Addr(), 1024), netip.AddrPortFrom(hostPath.Addr(), 65535),
	} {
		got, ok := d.udp.probe(query, from, now)
		if !ok || len(got) != 64 || string(got[:4]) != "RMP1" ||
			!bytes.Equal(got[4:20], query[4:20]) || !bytes.Equal(got[20:24], []byte{1, 2, 3, 4}) ||
			binary.BigEndian.Uint16(got[24:26]) != from.Port() ||
			!bytes.Equal(got[26:32], []byte{1, 0x23, 0x45, 0x67, 0x89, 0xab}) {
			t.Fatal("unexpected proof wire format")
		}
		mac := hmac.New(sha256.New, d.udp.key[:])
		mac.Write(got[:32])
		if !hmac.Equal(mac.Sum(nil), got[32:]) {
			t.Fatal("unexpected proof authenticator")
		}
	}
}

// Model recvfrom truncation and verify that the sole response goes back to
// the observed sender. This socket never leaves the test process.
type testSocket struct {
	packets [][]byte
	replies []netip.AddrPort
}

func (s *testSocket) ReadFromUDPAddrPort(dst []byte) (int, netip.AddrPort, error) {
	if len(s.packets) == 0 {
		return 0, netip.AddrPort{}, net.ErrClosed
	}
	n := copy(dst, s.packets[0])
	s.packets = s.packets[1:]
	return n, hostPath, nil
}
func (s *testSocket) SetWriteDeadline(time.Time) error { return nil }
func (s *testSocket) WriteToUDPAddrPort(data []byte, to netip.AddrPort) (int, error) {
	s.replies = append(s.replies, to)
	return len(data), nil
}

func TestProbeRejections(t *testing.T) {
	d := newDirectory()
	query := probeRequest()
	badMagic := probeRequest()
	copy(badMagic, "RMP1")
	s := testSocket{packets: [][]byte{nil, query[:63], append(query, 0), append(query, make([]byte, 2048)...), badMagic, query}}
	for i := 20; i < len(query); i++ {
		bad := probeRequest()
		bad[i] = 1
		s.packets = append(s.packets, bad)
	}
	d.udp.serve(&s)
	if len(s.replies) != 1 || s.replies[0] != hostPath {
		t.Fatal("invalid probe accepted or reply misdirected")
	}
	for _, invalid := range []string{
		"1.2.3.4:0", "1.2.3.4:1023", "127.0.0.1:48954", "192.168.1.1:4010",
		"100.64.1.1:5010", "224.1.1.1:9090", "[::ffff:1.2.3.4]:9999", "[::1]:9999",
	} {
		if _, ok := d.udp.probe(query, netip.MustParseAddrPort(invalid), time.Now()); ok {
			t.Fatal("probe accepted an invalid source")
		}
	}
}

func TestProbeBudget(t *testing.T) {
	d := newDirectory()
	now := time.Now()
	d.now = func() time.Time { return now }
	query := probeRequest()
	for i := range probeLimit {
		peer := netip.AddrPortFrom(hostPath.Addr(), uint16(4000+i))
		if _, ok := d.udp.probe(query, peer, now); !ok {
			t.Fatal("probe budget exhausted early")
		}
	}
	if _, ok := d.udp.probe(query, hostPath, now); ok {
		t.Fatal("port change bypassed probe budget")
	}
	for i := probeLimit; i < totalLimit; i++ {
		ip := netip.AddrFrom4([4]byte{9, 0, byte(i >> 8), byte(i)})
		if _, ok := d.udp.probe(query, netip.AddrPortFrom(ip, 5000), now); !ok {
			t.Fatal("unexpected global limit")
		}
	}
	if _, ok := d.udp.probe(query, guestPath, now); ok || len(d.udp.sources) > totalLimit {
		t.Fatal("global probe budget exceeded")
	}
	register(t, d) // A full UDP window does not consume HTTPS budgets.
	now = now.Add(time.Second)
	d.sweep()
	if len(d.udp.sources) != 0 {
		t.Fatal("stale UDP source retained")
	}
	proof(t, d, hostPath)
}

func TestProofValidation(t *testing.T) {
	d := newDirectory()
	now := time.Now()
	d.now = func() time.Time { return now }
	valid := proof(t, d, hostPath)
	encoded := base64.RawURLEncoding
	raw, _ := encoded.DecodeString(valid)
	reject := func(d *directory, text string, ip netip.Addr) {
		t.Helper()
		if _, code := d.acceptProof(text, ip); code != http.StatusConflict {
			t.Fatalf("expected 409, got %d", code)
		}
	}
	for i := range raw {
		bad := bytes.Clone(raw)
		bad[i] ^= 1
		reject(d, encoded.EncodeToString(bad), hostPath.Addr())
	}
	for _, bad := range []string{"", valid[1:], valid + "=", valid[:85] + "!"} {
		reject(d, bad, hostPath.Addr())
	}
	reject(newDirectory(), valid, hostPath.Addr())
	reject(d, valid, guestPath.Addr())
	now = now.Add(-time.Millisecond)
	reject(d, valid, hostPath.Addr())
	now = now.Add(time.Millisecond + 15*time.Second)
	if endpoint, code := d.acceptProof(valid, hostPath.Addr()); code != 0 || endpoint != hostPath {
		t.Fatal("boundary proof rejected")
	}
	d.sweep()
	reject(d, valid, hostPath.Addr())
	fresh := proof(t, d, hostPath)
	now = now.Add(15*time.Second + time.Millisecond)
	reject(d, fresh, hostPath.Addr())
	d.sweep()
	if len(d.spent) != 0 {
		t.Fatal("expired replay tags retained")
	}
}

func TestDirectPair(t *testing.T) {
	d := newDirectory()
	cert := testCert(t)
	c := directHost(t, d, cert)
	if c.TTL != 120 || !validID(c.ID) || c.Ticket == c.Owner {
		t.Fatal("invalid direct registration")
	}
	wrong := created{ID: c.ID, Owner: c.Ticket}
	expect(t, run(d, peerRequest(wrong)), http.StatusNotFound)
	expect(t, run(d, peerRequest(c)), http.StatusNoContent)
	expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusNoContent)
	got := decode[claimed](t, run(d, directClaim(c.ID, proof(t, d, guestPath))))
	if got.Address != hostIP || got.Port != hostPath.Port() || got.Cert != cert || got.Ticket != c.Ticket {
		t.Fatal("incorrect host endpoint or credentials")
	}
	if len(d.active) != 0 || len(d.pairs) != 1 {
		t.Fatal("spent registration retained")
	}
	expect(t, run(d, claimRequest(c.ID)), http.StatusNotFound)
	expect(t, run(d, directClaim(c.ID, proof(t, d, guestPath))), http.StatusNotFound)
	expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusNotFound)
	expect(t, run(d, peerRequest(wrong)), http.StatusNotFound)
	revoke(t, d, c.ID, wrong.Owner)
	for range 2 {
		peer := decode[endpoint](t, run(d, peerRequest(c)))
		if peer.Address != viewerIP || peer.Port != guestPath.Port() {
			t.Fatal("incorrect guest endpoint")
		}
	}
	revoke(t, d, c.ID, c.Owner)
	expect(t, run(d, peerRequest(c)), http.StatusNotFound)
	if len(d.pairs) != 0 {
		t.Fatal("revocation retained guest address")
	}
}

func TestDirectExpiry(t *testing.T) {
	d := newDirectory()
	now := time.Now()
	d.now = func() time.Time { return now }
	cert := testCert(t)
	c, expired := directHost(t, d, cert), directHost(t, d, cert)
	now = now.Add(119 * time.Second)
	expect(t, run(d, directClaim(c.ID, proof(t, d, guestPath))), http.StatusOK)
	now = now.Add(20*time.Second - time.Nanosecond)
	expect(t, run(d, peerRequest(expired)), http.StatusNotFound)
	expect(t, run(d, peerRequest(c)), http.StatusOK)
	now = now.Add(time.Nanosecond)
	expect(t, run(d, peerRequest(c)), http.StatusNotFound)
	d.sweep()
	if len(d.pairs)+len(d.active)+len(d.spent) != 0 {
		t.Fatal("expired direct state retained")
	}
}

func TestLegacyCompatibility(t *testing.T) {
	for _, mode := range []string{"TCP to TCP", "TCP to direct", "direct to TCP"} {
		t.Run(mode, func(t *testing.T) {
			d := newDirectory()
			var c created
			if mode == "TCP to direct" {
				c = directHost(t, d, testCert(t))
			} else {
				c = register(t, d)
			}
			r := claimRequest(c.ID)
			if mode == "direct to TCP" {
				r = directClaim(c.ID, proof(t, d, guestPath))
			}
			// Old clients reject even empty extra fields in the response.
			got := decode[struct{ Address, Ticket string }](t, run(d, r))
			if got.Address != hostIP || got.Ticket != c.Ticket || len(d.pairs) != 0 {
				t.Fatal("unexpected legacy response")
			}
			expect(t, run(d, peerRequest(c)), http.StatusNotFound)
			expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusNotFound)
		})
	}
}

func TestDirectConflictDoesNotConsumeID(t *testing.T) {
	d := newDirectory()
	cert := testCert(t)
	p := proof(t, d, hostPath)
	body := fmt.Sprintf(`{"proof":%q,"cert":%q}`, p, cert)
	expect(t, run(d, request("create-direct", viewerIP, body)), http.StatusConflict)
	if len(d.active) != 0 {
		t.Fatal("address mismatch created a code")
	}
	c := decode[created](t, run(d, request("create-direct", hostIP, body)))
	expect(t, run(d, request("create-direct", hostIP, body)), http.StatusConflict)
	r := directClaim(c.ID, p)
	r.Header.Set("X-Real-IP", hostIP)
	expect(t, run(d, r), http.StatusConflict)
	expect(t, run(d, directClaim(c.ID, "")), http.StatusConflict)
	expect(t, run(d, directClaim(c.ID, proof(t, d, hostPath))), http.StatusConflict)
	expect(t, run(d, peerRequest(c)), http.StatusNoContent)
	expect(t, run(d, directClaim(c.ID, proof(t, d, guestPath))), http.StatusOK)
}

func TestDirectRequestLimits(t *testing.T) {
	for _, bad := range []struct{ path, body string }{
		{"create-direct", `{"proof":"a"}`},
		{"create-direct", `{"owner":"a","proof":"a"}`},
		{"create-direct", `{"proof":"a","cert":"b","cert":"c"}`},
		{"claim-direct", `{"id":"RM-7K2X-9F4A","proof":"b","port":5321}`},
		{"claim-direct", `{"id":"RM-7K2X-9F4A","proof":"b","address":"1.2.3.4"}`},
		{"claim-direct", `{"proof":"a","proof":"b"}`},
		{"peer", `{"id":"RM-7K2X-9F4A","proof":"a"}`},
		{"check", `{"id":"RM-7K2X-9F4A","cert":"a"}`},
		{"claim", `{"proof":"a"}`},
	} {
		expect(t, run(newDirectory(), request(bad.path, hostIP, bad.body)), http.StatusBadRequest)
	}
	for _, cert := range []string{
		"", testCert(t) + "=", strings.Repeat("x", 256), strings.Repeat("!", 256),
		base64.RawURLEncoding.EncodeToString(make([]byte, 513)),
	} {
		d := newDirectory()
		body := fmt.Sprintf(`{"proof":%q,"cert":%q}`, proof(t, d, hostPath), cert)
		expect(t, run(d, request("create-direct", hostIP, body)), http.StatusBadRequest)
		if len(d.active) != 0 {
			t.Fatal("invalid certificate created a code")
		}
	}
	d := newDirectory()
	p := proof(t, d, hostPath)
	cert := testCert(t)
	body := fmt.Sprintf(`{"proof":%q,"cert":%q}`, p, cert)
	body += strings.Repeat(" ", 1024-len(body))
	expect(t, run(d, request("create-direct", hostIP, body+" ")), http.StatusRequestEntityTooLarge)
	for _, media := range []string{"text/plain", "application/json; charset=utf-16", "application/json; other=param"} {
		r := request("create-direct", hostIP, body)
		r.Header.Set("Content-Type", media)
		expect(t, run(d, r), http.StatusUnsupportedMediaType)
	}
	r := request("create-direct", hostIP, body)
	r.Header.Add("Content-Type", "application/json")
	expect(t, run(d, r), http.StatusUnsupportedMediaType)
	expect(t, run(d, request("create-direct", hostIP, body)), http.StatusOK)
}

func TestSharedPeerBudget(t *testing.T) {
	d := newDirectory()
	start := time.Now()
	now := start
	d.now = func() time.Time { return now }
	var owners [6]created
	cert := testCert(t)
	for i := range owners {
		owners[i] = directHost(t, d, cert)
	}
	for i := range 30 {
		now = start.Add(time.Duration(i) * 2 * time.Second)
		for _, c := range owners {
			expect(t, run(d, peerRequest(c)), http.StatusNoContent)
		}
	}
	now = start.Add(time.Minute - time.Nanosecond)
	c := owners[0]
	expect(t, run(d, peerRequest(c)), http.StatusTooManyRequests)
	expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusTooManyRequests)
	// A guest on the same address still has its own claim budget.
	r := directClaim(c.ID, proof(t, d, hostPath))
	r.Header.Set("X-Real-IP", hostIP)
	expect(t, run(d, r), http.StatusOK)
	now = start.Add(time.Minute)
	expect(t, run(d, peerRequest(c)), http.StatusOK)
	expect(t, run(d, peerRequest(owners[1])), http.StatusNoContent)
}

func TestDirectPairCapacity(t *testing.T) {
	d := newDirectory()
	now := time.Now()
	d.now = func() time.Time { return now }
	c := directHost(t, d, testCert(t))
	for i := range maxActive - 1 {
		d.active[fmt.Sprint(i)] = invitation{expires: now.Add(lifetime)}
	}
	expect(t, run(d, directClaim(c.ID, proof(t, d, guestPath))), http.StatusOK)
	expect(t, run(d, request("create", hostIP, "{}")), http.StatusServiceUnavailable)
	if len(d.pairs) != 1 || len(d.active) != maxActive-1 {
		t.Fatal("paired and pending codes must share a capacity bound")
	}
	now = now.Add(pairLifetime)
	d.sweep()
	register(t, d)
	if len(d.pairs) != 0 || len(d.active) != maxActive {
		t.Fatal("expired pair did not release its slot")
	}
}

func TestDirectBudgets(t *testing.T) {
	d := newDirectory()
	c := directHost(t, d, testCert(t))
	for i := 1; i < createLimit; i++ {
		register(t, d)
	}
	expect(t, run(d, request("create-direct", hostIP, "{}")), http.StatusTooManyRequests)
	for range checkLimit {
		expect(t, run(d, peerRequest(c)), http.StatusNoContent)
	}
	expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusTooManyRequests)
	for range claimLimit {
		expect(t, run(d, request("claim-direct", viewerIP, "{}")), http.StatusBadRequest)
	}
	expect(t, run(d, claimRequest(c.ID)), http.StatusTooManyRequests)
	revoke(t, d, c.ID, c.Owner)
	if _, ok := d.active[c.ID]; ok {
		t.Fatal("limits blocked revocation")
	}
	d = newDirectory()
	for i := range maxSpent {
		var tag [32]byte
		binary.BigEndian.PutUint64(tag[:], uint64(i))
		d.spent[tag] = d.now().Add(time.Minute).UnixMilli()
	}
	_, status := d.acceptProof(proof(t, d, hostPath), hostPath.Addr())
	if status != http.StatusServiceUnavailable || len(d.spent) != maxSpent {
		t.Fatal("replay storage not bounded")
	}
}

func TestConcurrentProofReuse(t *testing.T) {
	d := newDirectory()
	cert := testCert(t)
	a, b := directHost(t, d, cert), directHost(t, d, cert)
	p := proof(t, d, guestPath)
	start := make(chan struct{})
	results := make(chan *httptest.ResponseRecorder, 16)
	for i := range 16 {
		id := []string{a.ID, b.ID}[i%2]
		go func() {
			<-start
			results <- run(d, directClaim(id, p))
		}()
	}
	close(start)
	winners := 0
	for range 16 {
		result := <-results
		if result.Code == http.StatusOK {
			winners++
		} else {
			expect(t, result, http.StatusConflict)
		}
	}
	if winners != 1 || len(d.active) != 1 || len(d.pairs) != 1 {
		t.Fatal("one proof must authorize exactly one operation")
	}
}

func TestConcurrentDirectAndLegacyClaim(t *testing.T) {
	d := newDirectory()
	c := directHost(t, d, testCert(t))
	const n = 20
	start := make(chan struct{})
	results := make(chan *httptest.ResponseRecorder, n)
	for i := range n {
		r := claimRequest(c.ID)
		if i%2 == 0 {
			r = directClaim(c.ID, proof(t, d, guestPath))
		}
		go func() {
			<-start
			results <- run(d, r)
		}()
	}
	close(start)
	winners, direct := 0, false
	for range n {
		r := <-results
		if r.Code == http.StatusOK {
			winners++
			got := decode[claimed](t, r)
			direct = got.Port != 0
		} else {
			expect(t, r, http.StatusNotFound)
		}
	}
	if winners != 1 || direct != (len(d.pairs) == 1) {
		t.Fatal("mixed claim must have one matching winner")
	}
}
