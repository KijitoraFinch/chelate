// Go's standard HTTP server (net/http), compiled to WebAssembly for WASI
// preview 1 and run unmodified, on the listening socket the kernel opened
// as descriptor 4 (`chelate.listen=<port>`).
//
// GET /quit makes it exit; anything else gets a greeting.
package main

import (
	"fmt"
	"net"
	"net/http"
	"os"
	"sync/atomic"
	"time"
)

func main() {
	listener, err := net.FileListener(os.NewFile(4, "listener"))
	if err != nil {
		fmt.Fprintln(os.Stderr, "no listening socket on descriptor 4:", err)
		os.Exit(1)
	}

	var served atomic.Int64
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		served.Add(1)
		fmt.Fprintln(w, "hello from net/http in the guest")
	})
	http.HandleFunc("/quit", func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprintln(w, "bye")
		// After the answer is on its way.
		go func() {
			time.Sleep(50 * time.Millisecond)
			fmt.Println("served", served.Load(), "requests")
			os.Exit(0)
		}()
	})

	fmt.Println("serving")
	if err := http.Serve(listener, nil); err != nil {
		fmt.Fprintln(os.Stderr, "serve:", err)
		os.Exit(1)
	}
}
