// UDP discovery only reflects a fixed-size proof to the observed sender.
// Addresses are exchanged through the directory. Media never enters it.
package main

import (
	"bytes"
	"crypto/hmac"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/binary"
	"errors"
	"net"
	"net/http"
	"net/netip"
	"sync"
	"time"
)

const (
	datagramSize  = 64
	proofLifetime = 15 * time.Second
	pairLifetime  = 20 * time.Second
	maxSpent      = 8192
	probeLimit    = 12  // per source per second
	totalLimit    = 256 // across all inherited sockets per second
	maxDirectBody = 1024
)

// Keep UDP admission independent of HTTPS. A one-second window contains
// at most totalLimit distinct addresses. No per-packet workers or queues.
type discovery struct {
	key     [32]byte
	mu      sync.Mutex
	reset   time.Time
	total   int
	sources map[netip.Addr]int
}

func (u *discovery) allow(ip netip.Addr, now time.Time) bool {
	u.mu.Lock()
	defer u.mu.Unlock()
	if !now.Before(u.reset) {
		u.reset = now.Add(time.Second)
		u.total = 0
		clear(u.sources)
	}
	if u.total >= totalLimit || u.sources[ip] >= probeLimit {
		return false
	}
	u.total++
	u.sources[ip]++
	return true
}

// Forget senders even if there are no subsequent probes.
func (u *discovery) sweep(now time.Time) {
	u.mu.Lock()
	defer u.mu.Unlock()
	if !now.Before(u.reset) {
		clear(u.sources)
		u.total = 0
	}
}

func (u *discovery) tag(header []byte) [32]byte {
	mac := hmac.New(sha256.New, u.key[:])
	mac.Write(header)
	var result [32]byte
	mac.Sum(result[:0])
	return result
}

func (u *discovery) probe(query []byte, from netip.AddrPort, now time.Time) ([datagramSize]byte, bool) {
	var out [datagramSize]byte
	if len(query) != datagramSize || string(query[:4]) != "RMU1" ||
		!bytes.Equal(query[20:], out[20:]) || from.Port() < 1024 ||
		!publicIPv4(from.Addr()) || !u.allow(from.Addr(), now) {
		return out, false
	}
	copy(out[:4], "RMP1")
	copy(out[4:20], query[4:20])
	copy(out[20:24], from.Addr().AsSlice())
	// Bytes 24..31 contain the port followed by a 48-bit Unix millisecond
	// timestamp. Both fields are in network byte order.
	binary.BigEndian.PutUint64(out[24:32], uint64(now.UnixMilli()))
	binary.BigEndian.PutUint16(out[24:26], from.Port())
	tag := u.tag(out[:32])
	copy(out[32:], tag[:])
	return out, true
}

type datagramSocket interface {
	ReadFromUDPAddrPort([]byte) (int, netip.AddrPort, error)
	SetWriteDeadline(time.Time) error
	WriteToUDPAddrPort([]byte, netip.AddrPort) (int, error)
}

func (u *discovery) serve(conn datagramSocket) {
	// One extra byte distinguishes an oversized, truncated datagram from
	// an exact request. Never send a response to an address from the payload.
	var packet [datagramSize + 1]byte
	for {
		n, from, err := conn.ReadFromUDPAddrPort(packet[:])
		if err != nil {
			if errors.Is(err, net.ErrClosed) {
				return
			}
			time.Sleep(20 * time.Millisecond)
			continue
		}
		now := time.Now()
		if reply, ok := u.probe(packet[:n], from, now); ok {
			_ = conn.SetWriteDeadline(now.Add(250 * time.Millisecond))
			_, _ = conn.WriteToUDPAddrPort(reply[:], from)
		}
	}
}

// Proofs are bound to the public IPv4 observed independently by nginx.
// Retain only the authenticated tag and its expiration to prevent replays.
func (d *directory) acceptProof(raw string, ip netip.Addr) (netip.AddrPort, int) {
	var none netip.AddrPort
	if len(raw) != base64.RawURLEncoding.EncodedLen(datagramSize) {
		return none, http.StatusConflict
	}
	p, err := base64.RawURLEncoding.Strict().DecodeString(raw)
	if err != nil || len(p) != datagramSize || string(p[:4]) != "RMP1" {
		return none, http.StatusConflict
	}
	tag := d.udp.tag(p[:32])
	port := binary.BigEndian.Uint16(p[24:26])
	if !hmac.Equal(tag[:], p[32:]) || port < 1024 || !publicIPv4(ip) ||
		ip != netip.AddrFrom4([4]byte(p[20:24])) {
		return none, http.StatusConflict
	}
	stamp := int64(binary.BigEndian.Uint64(p[24:32]) & ((1 << 48) - 1))
	expires := stamp + proofLifetime.Milliseconds()
	d.mu.Lock()
	defer d.mu.Unlock()
	now := d.now().UnixMilli()
	_, spent := d.spent[tag]
	if spent || now < stamp || now > expires {
		return none, http.StatusConflict
	}
	if len(d.spent) >= maxSpent {
		return none, http.StatusServiceUnavailable
	}
	d.spent[tag] = expires
	return netip.AddrPortFrom(ip, port), 0
}

func validCertificate(raw string) bool {
	enc := base64.RawURLEncoding.Strict()
	if len(raw) < enc.EncodedLen(128) || len(raw) > enc.EncodedLen(512) {
		return false
	}
	der, err := enc.DecodeString(raw)
	if err != nil || enc.EncodedLen(len(der)) != len(raw) {
		return false
	}
	// The peer pins the certificate during TLS. The directory only checks
	// that this is a single DER certificate, never contacting an issuer.
	_, err = x509.ParseCertificate(der)
	return err == nil
}

// After a direct claim retain only the guest endpoint and owner proof.
type pair struct {
	guest   netip.AddrPort
	owner   ownerHash
	expires time.Time
}

type endpoint struct {
	Address string `json:"address"`
	Port    uint16 `json:"port"`
}

func (d *directory) peer(id, owner string) (endpoint, int) {
	d.mu.Lock()
	defer d.mu.Unlock()
	now := d.now()
	if entry, found := d.active[id]; entry.owner.matches(owner) && found && now.Before(entry.expires) {
		return endpoint{}, http.StatusNoContent
	}
	match, found := d.pairs[id]
	if !match.owner.matches(owner) || !found || !now.Before(match.expires) {
		return endpoint{}, http.StatusNotFound
	}
	return endpoint{match.guest.Addr().String(), match.guest.Port()}, http.StatusOK
}
