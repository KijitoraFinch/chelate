// Added to the server package when it is built for chelate (see
// ../build.sh). Not part of upstream.

package server

import (
	"fmt"
	"net"
	"os"
	"strconv"
)

// The descriptor the next listening socket is taken from. The kernel opens
// them from 4 up, in the order of its `chelate.listen` settings.
var inheritedNext = 4

// inheritedListener stands in for making a listening socket, which a WASI
// preview 1 program cannot do: it returns the next one the program was
// started with. The address is only what the listener then says it has.
func inheritedListener(network, address string) (net.Listener, error) {
	descriptor := inheritedNext
	inheritedNext++
	listener, err := net.FileListener(os.NewFile(uintptr(descriptor), "listener"))
	if err != nil {
		return nil, fmt.Errorf("no listening socket on descriptor %d for %s: %w", descriptor, address, err)
	}
	host, port, err := net.SplitHostPort(address)
	if err != nil {
		return nil, err
	}
	number, _ := strconv.Atoi(port)
	// A socket that was handed over does not know its address, and the
	// server asks.
	return &inherited{listener, &net.TCPAddr{IP: net.ParseIP(host), Port: number}}, nil
}

type inherited struct {
	net.Listener
	address net.Addr
}

func (l *inherited) Addr() net.Addr {
	return l.address
}
