package protocol

import (
	"bytes"
	"encoding/binary"
	"errors"
	"testing"
	"time"
)

func TestX25519HandshakeAndAntiReplay(t *testing.T) {
	psk := "super-secret-cs2world-test-key"

	// 1. Complete 1-RTT X25519 Handshake
	req, cliState, err := BuildConnectRequest(psk)
	if err != nil {
		t.Fatalf("BuildConnectRequest failed: %v", err)
	}
	if len(req) != 148 {
		t.Fatalf("expected 148B ConnectRequest, got %d", len(req))
	}

	okPkt, srvCodec, err := HandleConnectRequest(req, psk)
	if err != nil {
		t.Fatalf("HandleConnectRequest failed: %v", err)
	}
	if len(okPkt) != 92 {
		t.Fatalf("expected 92B ConnectOK, got %d", len(okPkt))
	}

	cliCodec, err := CompleteClientHandshake(okPkt, cliState)
	if err != nil {
		t.Fatalf("CompleteClientHandshake failed: %v", err)
	}
	if cliCodec.ConnID() != srvCodec.ConnID() {
		t.Fatalf("connID mismatch: client=%d server=%d", cliCodec.ConnID(), srvCodec.ConnID())
	}

	// 2. Verify wrong PSK is rejected during handshake
	if _, _, err := HandleConnectRequest(req, "wrong-psk"); !errors.Is(err, ErrHandshakeInvalid) {
		t.Fatalf("expected ErrHandshakeInvalid for wrong PSK, got %v", err)
	}

	// 3. Verify expired timestamp handshake replay (>60s old) is rejected
	oldReq := append([]byte(nil), req...)
	binary.BigEndian.PutUint64(oldReq[37:45], uint64(time.Now().Unix()-120))
	if _, _, err := HandleConnectRequest(oldReq, psk); !errors.Is(err, ErrHandshakeInvalid) {
		t.Fatalf("expected ErrHandshakeInvalid for stale timestamp, got %v", err)
	}

	// 4. Seal & Open normal bidirectional traffic
	msg := []byte("cs2world-v0.0.1-pfs-payload")
	wire1 := cliCodec.Seal(msg, ChannelCombatTick, 210)
	if len(wire1) != 210 {
		t.Fatalf("expected morphed 210B packet, got %d", len(wire1))
	}
	got, mode, _, err := srvCodec.Open(wire1)
	if err != nil {
		t.Fatalf("srvCodec.Open failed: %v", err)
	}
	if mode != ChannelCombatTick || !bytes.Equal(got, msg) {
		t.Fatalf("payload mismatch: mode=%d got=%q", mode, got)
	}

	// 5. Replay attack check: re-sending exact wire1 must trigger ErrReplayDetected
	if _, _, _, err := srvCodec.Open(wire1); !errors.Is(err, ErrReplayDetected) {
		t.Fatalf("expected ErrReplayDetected on duplicate packet, got %v", err)
	}

	// 6. Tamper outer AAD header check: flipping 1 bit in Seq must trigger ErrAuthFailed
	wire2 := cliCodec.Seal(msg, ChannelCombatTick, 210)
	tampered := append([]byte(nil), wire2...)
	tampered[8] ^= 0x01
	if _, _, _, err := srvCodec.Open(tampered); !errors.Is(err, ErrAuthFailed) {
		t.Fatalf("expected ErrAuthFailed on tampered AAD header, got %v", err)
	}

	// 7. Out-of-order delivery within 2048-packet window should succeed
	var burst [][]byte
	for i := 0; i < 2050; i++ {
		burst = append(burst, cliCodec.Seal([]byte("pkt"), ChannelCombatTick, 64))
	}
	// Accept highest packet in burst (seq = 2052, index = 2049)
	if _, _, _, err := srvCodec.Open(burst[2049]); err != nil {
		t.Fatalf("highest burst packet open failed: %v", err)
	}
	// Packet 2048 behind (index 1) must be rejected as outside 2048-bit window
	if _, _, _, err := srvCodec.Open(burst[1]); !errors.Is(err, ErrReplayDetected) {
		t.Fatalf("packet 2048 behind must fail with ErrReplayDetected, got %v", err)
	}
	// Packet 2047 behind (index 2) and 150 behind (index 1899) must succeed
	if _, _, _, err := srvCodec.Open(burst[2]); err != nil {
		t.Fatalf("packet 2047 behind should succeed within 2048-bit window, got %v", err)
	}
	if _, _, _, err := srvCodec.Open(burst[2]); !errors.Is(err, ErrReplayDetected) {
		t.Fatalf("replayed burst[2] must fail with ErrReplayDetected, got %v", err)
	}
	if _, _, _, err := srvCodec.Open(burst[1899]); err != nil {
		t.Fatalf("packet 150 behind should succeed within 2048-bit window, got %v", err)
	}

	// 8. Anti-amplification Valve probe gate check
	if IsValveHandshakeProbe([]byte{0x20, 0, 0}) {
		t.Fatalf("short 0x20 must not pass anti-amplification probe gate")
	}
	probe := make([]byte, 512)
	probe[0] = ValveChallengeRequest
	binary.LittleEndian.PutUint16(probe[1:3], 5)
	probe[3] = 0x0d
	binary.LittleEndian.PutUint32(probe[4:8], 0x12345678)
	if !IsValveHandshakeProbe(probe) {
		t.Fatalf("512B 0x20 probe should pass Valve probe gate")
	}
	rej := RejectForPacket(probe)
	if len(rej) != 512 || rej[0] != ValveConnectionClosed {
		t.Fatalf("expected 512B 0x24 reject, got len=%d lead=0x%02x", len(rej), rej[0])
	}
}
