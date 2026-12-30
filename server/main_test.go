package main

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strings"
	"testing"
	"time"
)

// These are only synthetic header values. No test contacts an external host.
const (
	hostIP   = "1.2.3.4"
	viewerIP = "8.8.8.8"
)

func request(path, ip, body string) *http.Request {
	r := httptest.NewRequest(http.MethodPost, "/v1/"+path, strings.NewReader(body))
	r.RemoteAddr = "127.0.0.1:1234"
	r.Header.Set("Content-Type", "application/json")
	r.Header.Set("X-Real-IP", ip)
	return r
}

func run(d *directory, r *http.Request) *httptest.ResponseRecorder {
	response := httptest.NewRecorder()
	d.ServeHTTP(response, r)
	return response
}

func expect(t *testing.T, response *httptest.ResponseRecorder, status int) {
	t.Helper()
	if response.Code != status {
		t.Fatalf("got status %d, want %d", response.Code, status)
	}
	if response.Header().Get("Cache-Control") != "no-store" ||
		response.Header().Get("Access-Control-Allow-Origin") != "" {
		t.Fatal("unexpected caching or cross-origin policy")
	}
	if status == http.StatusOK {
		if response.Header().Get("Content-Type") != "application/json" {
			t.Fatal("expected JSON response")
		}
	} else if response.Body.Len() != 0 {
		t.Fatal("unexpected response body")
	}
}

func decode[T any](t *testing.T, response *httptest.ResponseRecorder) T {
	t.Helper()
	expect(t, response, http.StatusOK)
	var value T
	d := json.NewDecoder(response.Body)
	d.DisallowUnknownFields()
	if d.Decode(&value) != nil || d.Decode(&struct{}{}) != io.EOF {
		t.Fatal("unexpected response structure")
	}
	return value
}

func register(t *testing.T, d *directory) created {
	t.Helper()
	r := request("create", hostIP, "{}")
	r.Header.Set("Forwarded", "for=192.168.1.1")
	r.Header.Set("X-Forwarded-For", viewerIP)
	c := decode[created](t, run(d, r))
	if !validID(c.ID) || c.TTL != 120 || c.Owner == c.Ticket {
		t.Fatal("invalid invitation")
	}
	for _, s := range []string{c.Ticket, c.Owner} {
		b, err := base64.RawURLEncoding.Strict().DecodeString(s)
		if err != nil || len(b) != 32 || len(s) != 43 {
			t.Fatal("invalid secret length or encoding")
		}
	}
	return c
}

func claimRequest(id string) *http.Request {
	return request("claim", viewerIP, fmt.Sprintf(`{"id":%q}`, id))
}

func checkRequest(id, owner string) *http.Request {
	return request("check", hostIP, fmt.Sprintf(`{"id":%q,"owner":%q}`, id, owner))
}

func revoke(t *testing.T, d *directory, id, owner string) {
	t.Helper()
	body := fmt.Sprintf(`{"owner":%q,"id":%q}`, owner, id)
	expect(t, run(d, request("revoke", hostIP, body)), http.StatusNoContent)
}

func TestOneUse(t *testing.T) {
	d := newDirectory()
	c := register(t, d)
	got := decode[claimed](t, run(d, claimRequest(c.ID)))
	if got.Address != hostIP || got.Ticket != c.Ticket || len(d.active) != 0 {
		t.Fatal("expected only the observed address and issued ticket")
	}
	expect(t, run(d, claimRequest(c.ID)), http.StatusNotFound)
	revoke(t, d, c.ID, c.Owner)
}

func TestOwnerCheck(t *testing.T) {
	d := newDirectory()
	first, second := register(t, d), register(t, d)
	for _, owner := range []string{"", first.Ticket, second.Owner, "not-the-owner"} {
		expect(t, run(d, checkRequest(first.ID, owner)), http.StatusNotFound)
	}
	expect(t, run(newDirectory(), checkRequest(first.ID, first.Owner)), http.StatusNotFound)
	for range 2 {
		expect(t, run(d, checkRequest(first.ID, first.Owner)), http.StatusNoContent)
	}
	expect(t, run(d, claimRequest(first.ID)), http.StatusOK)
	expect(t, run(d, checkRequest(first.ID, first.Owner)), http.StatusNotFound)
	revoke(t, d, second.ID, "wrong")
	expect(t, run(d, checkRequest(second.ID, second.Owner)), http.StatusNoContent)
	revoke(t, d, second.ID, second.Owner)
	expect(t, run(d, checkRequest(second.ID, second.Owner)), http.StatusNotFound)
}

func TestConcurrentOwnerCheck(t *testing.T) {
	for _, end := range []string{"claim", "revoke"} {
		t.Run(end, func(t *testing.T) {
			d := newDirectory()
			c := register(t, d)
			const n = 32
			start := make(chan struct{})
			results := make(chan *httptest.ResponseRecorder, n)
			for range n {
				go func() {
					<-start
					results <- run(d, checkRequest(c.ID, c.Owner))
				}()
			}
			close(start)
			if end == "claim" {
				expect(t, run(d, claimRequest(c.ID)), http.StatusOK)
			} else {
				revoke(t, d, c.ID, c.Owner)
			}
			// A racing check can see either state. Every later one sees 404.
			expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusNotFound)
			for range n {
				r := <-results
				if r.Code == http.StatusNoContent {
					expect(t, r, http.StatusNoContent)
				} else {
					expect(t, r, http.StatusNotFound)
				}
			}
			expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusNotFound)
		})
	}
}

func TestConcurrentClaim(t *testing.T) {
	d := newDirectory()
	c := register(t, d)
	const count = 64
	start := make(chan struct{})
	results := make(chan *httptest.ResponseRecorder, count)
	for i := range count {
		go func() {
			r := claimRequest(c.ID)
			r.Header.Set("X-Real-IP", fmt.Sprintf("8.8.8.%d", i+1))
			<-start
			results <- run(d, r)
		}()
	}
	close(start)
	winners := 0
	for range count {
		response := <-results
		if response.Code == http.StatusOK {
			winners++
			got := decode[claimed](t, response)
			if got.Ticket != c.Ticket || got.Address != hostIP {
				t.Fatal("incorrect claim result")
			}
		} else {
			expect(t, response, http.StatusNotFound)
		}
	}
	if winners != 1 {
		t.Fatalf("got %d winning claims", winners)
	}
}

func TestRevoke(t *testing.T) {
	d := newDirectory()
	first, second := register(t, d), register(t, d)
	if first.ID == second.ID || first.Owner == second.Owner || first.Ticket == second.Ticket {
		t.Fatal("invitations must be independent")
	}
	revoke(t, d, first.ID, second.Owner)
	revoke(t, d, first.ID, first.Ticket)
	revoke(t, d, first.ID, "")
	revoke(t, d, second.ID, second.Owner)
	revoke(t, d, second.ID, second.Owner)
	expect(t, run(d, claimRequest(second.ID)), http.StatusNotFound)
	got := decode[claimed](t, run(d, claimRequest(first.ID)))
	if got.Ticket != first.Ticket {
		t.Fatal("invalid owner revoked a code")
	}
}

func TestExpiry(t *testing.T) {
	d := newDirectory()
	now := time.Unix(1, 0)
	d.now = func() time.Time { return now }
	a, b := register(t, d), register(t, d)
	register(t, d)
	now = now.Add(120*time.Second - time.Nanosecond)
	d.sweep()
	expect(t, run(d, claimRequest(a.ID)), http.StatusOK)
	expect(t, run(d, checkRequest(b.ID, b.Owner)), http.StatusNoContent)
	now = now.Add(time.Nanosecond)
	// Expiration is enforced even before the next cleanup tick.
	expect(t, run(d, checkRequest(b.ID, b.Owner)), http.StatusNotFound)
	expect(t, run(d, claimRequest(b.ID)), http.StatusNotFound)
	now = now.Add(time.Minute)
	d.sweep()
	if len(d.active)+len(d.sources) != 0 {
		t.Fatal("idle directory retained expired data")
	}
}

func TestPeerValidation(t *testing.T) {
	for _, ip := range []string{
		"", "host.example", "1.2.3.4:5", "1.2.3.4,8.8.8.8", "127.0.0.1", "0.1.2.3",
		"10.0.0.1", "100.64.0.1", "100.127.255.255", "169.254.1.1", "172.16.0.1",
		"192.168.1.1", "192.0.0.8", "192.0.2.1", "192.31.196.1", "192.52.193.1",
		"192.88.99.1", "192.175.48.1", "198.18.1.1", "198.19.1.1", "198.51.100.1",
		"203.0.113.1", "224.1.2.3", "239.1.2.3", "240.1.2.3", "255.255.255.255",
		"::1", "::ffff:1.2.3.4", "2606:4700:4700::1111",
	} {
		expect(t, run(newDirectory(), request("create", ip, "{}")), http.StatusForbidden)
	}
	for _, ip := range []string{"100.63.255.255", "100.128.0.1", "172.15.0.1", "172.32.0.1"} {
		expect(t, run(newDirectory(), request("create", ip, "{}")), http.StatusOK)
	}
	r := request("create", hostIP, "{}")
	r.RemoteAddr = "192.168.1.2:7666"
	expect(t, run(newDirectory(), r), http.StatusForbidden)
	r = request("create", hostIP, "{}")
	r.Header.Add("X-Real-IP", viewerIP)
	expect(t, run(newDirectory(), r), http.StatusForbidden)
	r = request("create", hostIP, "{}")
	r.Header.Del("X-Real-IP")
	r.Header.Add("X-Forwarded-For", viewerIP)
	expect(t, run(newDirectory(), r), http.StatusForbidden)
}

func TestBadRequests(t *testing.T) {
	for _, test := range []struct{ path, body string }{
		{"create", ""}, {"create", "null"}, {"create", "[]"}, {"create", "{} {}"},
		{"create", `{"address":"1.2.3.4"}`}, {"create", `{"port":48952}`},
		{"claim", `{"id":"RM-7K2X-9F4A","id":"RM-7K2X-9F4A"}`},
		{"claim", `{"id":"RM-7K2X-9F4A","owner":""}`},
		{"claim", `{"ID":"RM-7K2X-9F4A"}`}, {"claim", `{"id":null}`},
		{"claim", `{"id":{}}`}, {"claim", `{"id":123}`}, {"claim", `{"id":`},
		{"claim", `{"id":"RM-7K2X-9F4A"}null`}, {"claim", `{"owner":"RM-7K2X-9F4A"}`},
		{"claim", `{"id":"RM-7K2X-9F4A"`}, {"claim", `{"id":"RM-7K2X-9F4A",}`},
		{"revoke", `{"id":"RM-7K2X-9F4A"}`}, {"revoke", `{"owner":"bogus"}`},
		{"check", `{"id":"RM-7K2X-9F4A"}`}, {"check", `{"owner":"bogus"}`},
		{"check", `{"id":"RM-7K2X-9F4A","owner":"bogus","ip":"1.2.3.4"}`},
		{"check", `{"id":"RM-7K2X-9F4A","owner":"a","owner":"b"}`},
		{"revoke", "{\"id\":\"RM-7K2X-9F4A\",\"owner\":\"\xff\"}"},
	} {
		expect(t, run(newDirectory(), request(test.path, hostIP, test.body)), http.StatusBadRequest)
	}
	for _, id := range []string{
		"rm-7K2X-9F4A", "RM-7k2X-9F4A", "RM-7K2X-9F4", "RM-7K2X-9F4A0",
		"RM-OI01-9F4A", "RM-7K2X_9F4A", "RM-7K2X-9F4 ", "",
	} {
		expect(t, run(newDirectory(), claimRequest(id)), http.StatusBadRequest)
	}
	expect(t, run(newDirectory(), claimRequest("RM-7K2X-9F4A")), http.StatusNotFound)
	expect(t, run(newDirectory(), request("healthz", hostIP, "{}")), http.StatusMethodNotAllowed)
	for _, path := range []string{"create?token=x", "create/", "cr%65ate", "unknown"} {
		expect(t, run(newDirectory(), request(path, hostIP, "{}")), http.StatusNotFound)
	}
	for _, method := range []string{"GET", "OPTIONS", "PUT", "DELETE"} {
		r := request("create", hostIP, "{}")
		r.Method = method
		r.Header.Set("Origin", "https://example.invalid")
		expect(t, run(newDirectory(), r), http.StatusMethodNotAllowed)
	}
	for _, typ := range []string{"", "text/plain", "application/x-www-form-urlencoded"} {
		r := request("create", hostIP, "{}")
		r.Header.Set("Content-Type", typ)
		expect(t, run(newDirectory(), r), http.StatusUnsupportedMediaType)
	}
	r := request("create", hostIP, "{}")
	r.Header.Set("Content-Encoding", "gzip")
	expect(t, run(newDirectory(), r), http.StatusUnsupportedMediaType)
	body := "{}" + strings.Repeat(" ", maxBody-2)
	expect(t, run(newDirectory(), request("create", hostIP, body)), http.StatusOK)
	r = request("create", hostIP, body+" ")
	expect(t, run(newDirectory(), r), http.StatusRequestEntityTooLarge)
	r.ContentLength = -1
	expect(t, run(newDirectory(), r), http.StatusRequestEntityTooLarge)
}

func TestLimits(t *testing.T) {
	d := newDirectory()
	now := time.Now()
	d.now = func() time.Time { return now }
	var last created
	for range createLimit {
		last = register(t, d)
	}
	expect(t, run(d, request("create", hostIP, "{}")), http.StatusTooManyRequests)
	for range claimLimit {
		expect(t, run(d, request("claim", hostIP, "{}")), http.StatusBadRequest)
	}
	expect(t, run(d, request("claim", hostIP, "{}")), http.StatusTooManyRequests)
	expect(t, run(d, checkRequest(last.ID, last.Owner)), http.StatusNoContent)
	revoke(t, d, last.ID, last.Owner)
	expect(t, run(d, claimRequest(last.ID)), http.StatusNotFound)
	expect(t, run(d, request("create", viewerIP, "{}")), http.StatusOK)
	now = now.Add(time.Minute)
	register(t, d)
}

func TestOwnerCheckBudget(t *testing.T) {
	d := newDirectory()
	start := time.Now()
	now := start
	d.now = func() time.Time { return now }
	var owners [createLimit]created
	for i := range owners {
		owners[i] = register(t, d)
	}
	// Six hosts sharing an IPv4 can poll every three seconds for a minute.
	for i := range 20 {
		now = start.Add(time.Duration(i) * 3 * time.Second)
		for _, c := range owners {
			expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusNoContent)
		}
	}
	c := owners[0]
	for i := 20 * len(owners); i < checkLimit; i++ {
		expect(t, run(d, checkRequest(c.ID, "wrong")), http.StatusNotFound)
	}
	expect(t, run(d, checkRequest(c.ID, c.Owner)), http.StatusTooManyRequests)
	r := claimRequest(c.ID)
	r.Header.Set("X-Real-IP", hostIP)
	expect(t, run(d, r), http.StatusOK)
	revoke(t, d, owners[1].ID, owners[1].Owner)
	now = start.Add(time.Minute)
	expect(t, run(d, checkRequest(owners[1].ID, owners[1].Owner)), http.StatusNotFound)
	expect(t, run(d, checkRequest(owners[2].ID, owners[2].Owner)), http.StatusNoContent)
}

func TestMemoryBounds(t *testing.T) {
	d := newDirectory()
	now := time.Now()
	d.now = func() time.Time { return now }
	for i := range maxActive {
		d.active[fmt.Sprint(i)] = invitation{expires: now.Add(lifetime)}
	}
	original := request("create", hostIP, "{}")
	expect(t, run(d, original), http.StatusServiceUnavailable)
	for i := range maxSources - 1 {
		ip := netip.AddrFrom4([4]byte{9, 0, byte(i >> 8), byte(i)})
		d.sources[ip] = budget{reset: now.Add(time.Minute)}
	}
	expect(t, run(d, claimRequest("RM-7K2X-9F4A")), http.StatusServiceUnavailable)
	if len(d.active) != maxActive || len(d.sources) != maxSources {
		t.Fatal("capacity exceeded")
	}
	now = now.Add(lifetime)
	d.sweep()
	register(t, d)
}

func TestLoopback(t *testing.T) {
	s := httptest.NewServer(newDirectory())
	defer s.Close()
	response, err := s.Client().Get(s.URL + "/v1/healthz")
	if err != nil {
		t.Fatal("health check failed")
	}
	defer response.Body.Close()
	var health struct {
		OK bool `json:"ok"`
	}
	if response.StatusCode != http.StatusOK || json.NewDecoder(response.Body).Decode(&health) != nil || !health.OK {
		t.Fatal("invalid health response")
	}
	post := func(path, ip, body string, status int, result any) {
		t.Helper()
		r, err := http.NewRequest(http.MethodPost, s.URL+"/v1/"+path, strings.NewReader(body))
		if err != nil {
			t.Fatal("invalid test request")
		}
		r.Header.Set("X-Real-IP", ip)
		r.Header.Set("Content-Type", "application/json; charset=utf-8")
		response, err := s.Client().Do(r)
		if err != nil {
			t.Fatal("loopback request failed")
		}
		defer response.Body.Close()
		if response.StatusCode != status || response.Header.Get("Cache-Control") != "no-store" {
			t.Fatalf("unexpected loopback response %d", response.StatusCode)
		}
		if result != nil && json.NewDecoder(response.Body).Decode(result) != nil {
			t.Fatal("invalid response JSON")
		}
	}
	var c created
	var peer claimed
	post("create", hostIP, "{}", http.StatusOK, &c)
	owner := fmt.Sprintf(`{"id":%q,"owner":%q}`, c.ID, c.Owner)
	post("check", hostIP, owner, http.StatusNoContent, nil)
	body := fmt.Sprintf(`{"id":%q}`, c.ID)
	post("claim", viewerIP, body, http.StatusOK, &peer)
	if peer.Address != hostIP || peer.Ticket != c.Ticket || !validID(c.ID) {
		t.Fatal("invalid loopback claim")
	}
	post("claim", viewerIP, body, http.StatusNotFound, nil)
	post("check", hostIP, owner, http.StatusNotFound, nil)
	post("revoke", hostIP, owner, http.StatusNoContent, nil)
}
