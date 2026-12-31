// The service never binds a UDP port. systemd owns the discovery sockets,
// which may be bound to separate local addresses on a multihomed server.
package main

import (
	"errors"
	"net"
	"os"
	"strconv"
	"syscall"
)

const (
	firstFD       = 3
	maxSockets    = 16
	discoveryPort = 48954
)

var errActivation = errors.New("invalid discovery socket activation")

func activationCount(pid, descriptors string) (int, error) {
	n, err := strconv.Atoi(descriptors)
	if pid != strconv.Itoa(os.Getpid()) || err != nil || n < 1 || n > maxSockets ||
		strconv.Itoa(n) != descriptors {
		return 0, errActivation
	}
	return n, nil
}

func validSocket(fd int) bool {
	kind, err := syscall.GetsockoptInt(fd, syscall.SOL_SOCKET, syscall.SO_TYPE)
	if err != nil || kind != syscall.SOCK_DGRAM {
		return false
	}
	protocol, err := syscall.GetsockoptInt(fd, syscall.SOL_SOCKET, syscall.SO_PROTOCOL)
	if err != nil || protocol != syscall.IPPROTO_UDP {
		return false
	}
	addr, err := syscall.Getsockname(fd)
	local, ok := addr.(*syscall.SockaddrInet4)
	if err != nil || !ok || local.Port != discoveryPort {
		return false
	}
	_, err = syscall.Getpeername(fd)
	return err == syscall.ENOTCONN
}

func activatedSockets() ([]*net.UDPConn, error) {
	pid, hasPID := os.LookupEnv("LISTEN_PID")
	fds, hasFDs := os.LookupEnv("LISTEN_FDS")
	if !hasPID && !hasFDs {
		return nil, nil
	}
	n, err := activationCount(pid, fds)
	if err != nil {
		return nil, err
	}
	for _, k := range []string{"LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES", "LISTEN_PIDFDID"} {
		_ = os.Unsetenv(k)
	}
	// Check the complete range before FilePacketConn duplicates any fd.
	for fd := firstFD; fd < firstFD+n; fd++ {
		if !validSocket(fd) {
			return nil, errActivation
		}
		syscall.CloseOnExec(fd)
	}
	sockets := make([]*net.UDPConn, 0, n)
	for fd := firstFD; fd < firstFD+n; fd++ {
		file := os.NewFile(uintptr(fd), "remora-discovery")
		packet, err := net.FilePacketConn(file)
		_ = file.Close()
		socket, ok := packet.(*net.UDPConn)
		if err != nil || !ok {
			if packet != nil {
				_ = packet.Close()
			}
			for _, previous := range sockets {
				_ = previous.Close()
			}
			return nil, errActivation
		}
		sockets = append(sockets, socket)
	}
	return sockets, nil
}
