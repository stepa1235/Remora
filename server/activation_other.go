//go:build !linux

package main

import "net"

// Socket activation is specific to the Linux deployment.
func activatedSockets() ([]*net.UDPConn, error) { return nil, nil }
