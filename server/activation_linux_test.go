package main

import (
	"bytes"
	"context"
	"net"
	"os"
	"os/exec"
	"strconv"
	"testing"
	"time"
)

func TestActivationSettings(t *testing.T) {
	pid := strconv.Itoa(os.Getpid())
	for _, invalid := range [][2]string{
		{"", "1"}, {"0", "1"}, {"0" + pid, "1"}, {pid, ""}, {pid, "0"},
		{pid, "01"}, {pid, "+1"}, {pid, "1 "}, {pid, "-1"}, {pid, "17"},
	} {
		if _, err := activationCount(invalid[0], invalid[1]); err == nil {
			t.Fatal("invalid activation environment accepted")
		}
	}
	for _, valid := range []int{1, 2, maxSockets} {
		if n, err := activationCount(pid, strconv.Itoa(valid)); err != nil || n != valid {
			t.Fatal("valid activation environment rejected")
		}
	}
	for _, key := range []string{"LISTEN_PID", "LISTEN_FDS"} {
		t.Setenv(key, "")
		_ = os.Unsetenv(key)
	}
	if sockets, err := activatedSockets(); err != nil || len(sockets) != 0 {
		t.Fatal("missing environment must keep HTTP-only startup")
	}
	t.Setenv("LISTEN_FDS", "2")
	if _, err := activatedSockets(); err == nil {
		t.Fatal("accepted descriptors without a PID")
	}
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	defer w.Close()
	if validSocket(int(r.Fd())) {
		t.Fatal("non-socket descriptor accepted")
	}
}

// REMORA_TEST_ACTIVATION=1 go test -run '^TestIsolatedActivation$' -count=1
// Only systemd-socket-activate inside a private network namespace binds ports.
func TestIsolatedActivation(t *testing.T) {
	switch os.Getenv("REMORA_TEST_ACTIVATION") {
	case "1":
		exe, err := os.Executable()
		if err != nil {
			t.Fatal(err)
		}
		ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, "bwrap",
			"--unshare-all", "--die-with-parent", "--new-session", "--cap-drop", "ALL",
			"--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
			"--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
			"--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--dir", "/etc",
			"--ro-bind", exe, "/activation.test", "--chdir", "/tmp", "--",
			"/usr/bin/systemd-socket-activate", "--datagram", "--now",
			"--listen=127.0.0.1:48954", "--listen=127.0.0.2:48954",
			"--setenv=REMORA_TEST_ACTIVATION=child",
			"/activation.test", "-test.run=^TestIsolatedActivation$", "-test.v")
		cmd.Env = []string{"PATH=/usr/bin:/bin", "LANG=C"}
		out, err := cmd.CombinedOutput()
		if err != nil || !bytes.Contains(out, []byte("--- PASS: TestIsolatedActivation")) {
			t.Fatalf("isolated socket activation failed: %v\n%s", err, out)
		}
		return
	case "child":
		exe, err := os.Executable()
		if err != nil || exe != "/activation.test" {
			t.Fatal("not in the isolated test environment")
		}
	default:
		t.Skip("requires REMORA_TEST_ACTIVATION=1, bwrap and systemd-socket-activate --now")
	}
	interfaces, err := net.Interfaces()
	if err != nil || len(interfaces) != 1 || interfaces[0].Flags&net.FlagLoopback == 0 {
		t.Fatal("isolated loopback required")
	}
	sockets, err := activatedSockets()
	if err != nil || len(sockets) != 2 {
		t.Fatal("missing activated sockets")
	}
	for i, socket := range sockets {
		defer socket.Close()
		addr := socket.LocalAddr().(*net.UDPAddr)
		if !addr.IP.Equal(net.IPv4(127, 0, 0, byte(i+1))) || addr.Port != discoveryPort {
			t.Fatal("unexpected listener")
		}
		client, err := net.DialUDP("udp4", nil, addr)
		if err != nil {
			t.Fatal(err)
		}
		defer client.Close()
		packet := probeRequest()
		if _, err = client.Write(packet); err != nil {
			t.Fatal(err)
		}
		_ = socket.SetReadDeadline(time.Now().Add(time.Second))
		var data [65]byte
		n, from, err := socket.ReadFromUDPAddrPort(data[:])
		if err != nil || !from.Addr().IsLoopback() || !bytes.Equal(packet, data[:n]) {
			t.Fatal("activated socket did not receive the submitted packet")
		}
	}
	if more, err := activatedSockets(); err != nil || len(more) != 0 {
		t.Fatal("activation must be consumed only once")
	}
}
