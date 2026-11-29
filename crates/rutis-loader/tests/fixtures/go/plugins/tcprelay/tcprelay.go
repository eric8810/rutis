// Package tcprelay is a Go connection plugin for the #1411 tests: it dials
// a real TCP address, frames messages with a four-byte big-endian length
// (16 MiB per frame, as the network plugin's TCP bridge does), and hands
// the connection to rutis/sessions.open with that per-message limit.
package tcprelay

import (
	"context"
	"encoding/binary"
	"io"
	"net"
	"sync"

	"github.com/arcships/rutis/go/rutis"
)

// maxMessage is what far.send takes. It is the same 16 MiB the real TCP
// bridge uses, so a 17 MiB frame must be chunked by the session.
const maxMessage = 16 << 20

// Config is the row's TCP address.
type Config struct {
	Address string `json:"address"`
}

// CloseReason is the rutis channel close record.
type CloseReason struct {
	Kind   string `json:"kind"`
	Reason string `json:"reason,omitempty"`
}

// Far is the connection end sessions.open takes.
type Far struct {
	Send  func([]byte) error `json:"send"`
	Close func(CloseReason)  `json:"close"`
}

// Near is the session end sessions.open returns.
type Near struct {
	Receive func(context.Context, []byte) error
	End     func(context.Context, CloseReason) error
}

// Options is sessions.open's optional channel capability declaration.
type Options struct {
	MaxMessage int `json:"maxMessage,omitempty"`
}

// Sessions is the host service rutis/sessions.
type Sessions struct {
	Open func(context.Context, Far, Options) (Near, error)
}

// Plugin dials Config.Address and serves a session on it.
var Plugin = rutis.Define(rutis.Plugin[Config]{
	Name:   "tcp_relay",
	Inject: []string{"rutis/sessions"},
	Apply: func(ctx *rutis.Ctx, config Config) error {
		var sessions Sessions
		if err := ctx.Use("rutis/sessions", &sessions); err != nil {
			return err
		}
		conn, err := net.Dial("tcp", config.Address)
		if err != nil {
			return err
		}
		ctx.Effect(func(context.Context) error {
			conn.Close()
			return nil
		})

		var writer sync.Mutex
		send := func(message []byte) error {
			writer.Lock()
			defer writer.Unlock()
			var header [4]byte
			binary.BigEndian.PutUint32(header[:], uint32(len(message)))
			if _, err := conn.Write(header[:]); err != nil {
				return err
			}
			_, err := conn.Write(message)
			return err
		}
		close := func(CloseReason) {
			conn.Close()
		}
		near, err := sessions.Open(ctx, Far{Send: send, Close: close}, Options{MaxMessage: maxMessage})
		if err != nil {
			conn.Close()
			return err
		}
		go read(ctx, conn, near)
		return nil
	},
})

// read frames the admitted stream back to the session, as its far end.
func read(ctx context.Context, conn net.Conn, near Near) {
	defer conn.Close()
	for {
		var header [4]byte
		if _, err := io.ReadFull(conn, header[:]); err != nil {
			end(ctx, near)
			return
		}
		size := binary.BigEndian.Uint32(header[:])
		if size > maxMessage {
			_ = near.End(ctx, CloseReason{Kind: "rejected", Reason: "frame-too-large"})
			return
		}
		body := make([]byte, size)
		if _, err := io.ReadFull(conn, body); err != nil {
			end(ctx, near)
			return
		}
		if err := near.Receive(ctx, body); err != nil {
			end(ctx, near)
			return
		}
	}
}

// end says the far end finished, unless the row is going.
func end(ctx context.Context, near Near) {
	if ctx.Err() == nil {
		_ = near.End(ctx, CloseReason{Kind: "done"})
	}
}
