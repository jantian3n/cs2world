package a2s

import (
	"bytes"
	"encoding/binary"
	"strings"
	"testing"
)

func TestResponderRealismAndChallengeValidation(t *testing.T) {
	r := NewResponder(ServerConfig{})

	// 1. Default server name must not use anachronistic 128Tick
	info := r.HandleQuery(infoQueryPrefix)
	if len(info) < 10 || info[4] != RespA2SInfo {
		t.Fatalf("expected A2S_INFO response, got len=%d", len(info))
	}
	if strings.Contains(string(info), "128Tick") {
		t.Fatalf("default A2S_INFO still contains 128Tick")
	}

	// 2. Truncated 5B T probe and unknown A2S opcodes must be ignored (no amplification)
	if got := r.HandleQuery([]byte{0xff, 0xff, 0xff, 0xff, ReqA2SInfo}); got != nil {
		t.Fatalf("truncated A2S_INFO query should be ignored, got %dB", len(got))
	}
	if got := r.HandleQuery([]byte{0xff, 0xff, 0xff, 0xff, 'X'}); got != nil {
		t.Fatalf("unknown A2S opcode should be ignored, got %dB", len(got))
	}

	// 3. A2S_PLAYER rejects forged challenge and accepts issued challenge
	forged := []byte{0xff, 0xff, 0xff, 0xff, ReqA2SPlayer, 0xef, 0xbe, 0xad, 0xde}
	chal := r.HandleQuery(forged)
	if len(chal) != 9 || chal[4] != RespChallenge {
		t.Fatalf("forged A2S_PLAYER challenge should trigger 0x41 challenge, got %x", chal)
	}

	validReq := append([]byte{0xff, 0xff, 0xff, 0xff, ReqA2SPlayer}, chal[5:9]...)
	players := r.HandleQuery(validReq)
	if len(players) < 6 || players[4] != RespA2SPlayer {
		t.Fatalf("valid A2S_PLAYER challenge failed, got %x", players)
	}

	// 4. A2S_INFO player count matches A2S_PLAYER roster length
	// Skip header(5) + proto(1) + 4 null-terminated strings + appid(2) -> playerCount byte
	body := info[6:]
	for i := 0; i < 4; i++ {
		idx := bytes.IndexByte(body, 0)
		if idx < 0 {
			t.Fatalf("malformed A2S_INFO strings")
		}
		body = body[idx+1:]
	}
	appID := binary.LittleEndian.Uint16(body[0:2])
	if appID != CS2AppID {
		t.Fatalf("expected appID=%d, got %d", CS2AppID, appID)
	}
	infoPlayers := body[2]
	if infoPlayers != players[5] {
		t.Fatalf("A2S_INFO players (%d) != A2S_PLAYER roster (%d)", infoPlayers, players[5])
	}
}
