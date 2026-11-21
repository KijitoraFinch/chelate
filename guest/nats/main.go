// NATS server (github.com/nats-io/nats-server), compiled to WebAssembly for
// WASI preview 1.
//
// The server is the upstream module. One line is added to it when it is
// built (see build.sh): a preview 1 program cannot make a listening socket,
// so the server takes the one the kernel opened for it as descriptor 4
// (`chelate.listen=<port>`).
//
// This file stands in for upstream's main.go, which it follows, and adds
// one thing: a message on the subject `chelate.quit` shuts the server down.
// The server otherwise ends on a signal, and there are none here.
package main

import (
	"bufio"
	"flag"
	"fmt"
	"os"
	"strings"
	"time"

	"github.com/nats-io/nats-server/v2/server"
)

const quitSubject = "chelate.quit"

func main() {
	exe := "nats-server"
	fs := flag.NewFlagSet(exe, flag.ExitOnError)
	opts, err := server.ConfigureOptions(fs, os.Args[1:],
		server.PrintServerAndExit,
		fs.Usage,
		server.PrintTLSHelpAndDie)
	if err != nil {
		server.PrintAndDie(fmt.Sprintf("%s: %s", exe, err))
	}

	s, err := server.NewServer(opts)
	if err != nil {
		server.PrintAndDie(fmt.Sprintf("%s: %s", exe, err))
	}
	s.ConfigureLogger()
	if err := server.Run(s); err != nil {
		server.PrintAndDie(err.Error())
	}

	go quitWhenAsked(s)
	s.WaitForShutdown()
}

// quitWhenAsked subscribes to the quit subject, as a client inside the
// server's own process, and shuts the server down when a message arrives.
func quitWhenAsked(s *server.Server) {
	if !s.ReadyForConnections(time.Minute) {
		return
	}
	conn, err := s.InProcessConn()
	if err != nil {
		fmt.Fprintln(os.Stderr, "cannot listen for the request to quit:", err)
		return
	}
	lines := bufio.NewReader(conn)
	// The server speaks first, and this connection has no buffer: until its
	// greeting is read, it does not get to hear anything.
	if _, err := lines.ReadString('\n'); err != nil {
		return
	}
	fmt.Fprintf(conn, "CONNECT {\"verbose\":false}\r\nSUB %s 1\r\n", quitSubject)
	for {
		line, err := lines.ReadString('\n')
		if err != nil {
			return
		}
		switch {
		case strings.HasPrefix(line, "PING"):
			fmt.Fprint(conn, "PONG\r\n")
		case strings.HasPrefix(line, "MSG "+quitSubject):
			fmt.Println("asked to quit")
			s.Shutdown()
			return
		}
	}
}
