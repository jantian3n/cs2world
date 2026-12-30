package a2s

import (
	"bytes"
	"encoding/binary"
	"math"
	"math/rand"
	"sync"
	"time"
)

// Valve Source Engine Query Constants
// Reference: https://developer.valvesoftware.com/wiki/Server_queries
const (
	HeaderPrefix      = uint32(0xFFFFFFFF)
	ReqA2SInfo        = byte(0x54) // 'T' - TSource Engine Query\x00
	ReqA2SPlayer      = byte(0x55) // 'U'
	ReqA2SRules       = byte(0x56) // 'V'
	RespChallenge     = byte(0x41) // 'A'
	RespA2SInfo       = byte(0x49) // 'I'
	RespA2SPlayer     = byte(0x44) // 'D'
	CS2AppID          = uint16(730)
	SourceProtocolVer = byte(0x11) // Protocol 17

	challengeSlots = 64
	challengeTTL   = 30 * time.Second
)

var infoQueryPrefix = []byte("\xff\xff\xff\xffTSource Engine Query\x00")

type ServerConfig struct {
	ServerName  string   `json:"server_name"`
	Maps        []string `json:"maps"`
	MaxPlayers  byte     `json:"max_players"`
	GameVersion string   `json:"game_version"`
	MapCycleMin int      `json:"map_cycle_minutes"`
}

type fakePlayer struct {
	Name     string
	Score    int32
	JoinedAt time.Time
}

type challengeSlot struct {
	token  uint32
	issued time.Time
}

// Responder simulates an authentic Counter-Strike 2 community dedicated server
// capable of passing Steam Server Browser, SourceQuery tools, and active probes.
type Responder struct {
	cfg        ServerConfig
	mu         sync.Mutex
	startTime  time.Time
	players    []fakePlayer
	challenges [challengeSlots]challengeSlot
	cursor     int
}

var defaultPlayerPool = []string{
	"s1mple_cn", "Niko_Peek", "m0NESY_fan", "DonkStyle", "ZywOo_AWP",
	"KarriganIGL", "ropz_lurk", "B1T_Headshot", "JameTime", "Twistzz_HK",
	"Sh1ro_Clutch", "Device_95", "XANTARESpeek", "Stewie2k_Smoke", "FalleN_BR",
	"Frozen_SK", "Rain_Entry", "Broky_Sniper", "flameZ_entry", "Spinx_Anchor",
	"w0nderful_awp", "huNter_mid", "jL_clutch", "torzsi_eco",
}

func NewResponder(cfg ServerConfig) *Responder {
	if cfg.ServerName == "" {
		cfg.ServerName = "[Asia/HK] CS2 5v5 Competitive Practice #3 | Sub-Tick"
	}
	if len(cfg.Maps) == 0 {
		cfg.Maps = []string{"de_mirage", "de_inferno", "de_dust2", "de_ancient", "de_nuke"}
	}
	if cfg.MaxPlayers == 0 {
		cfg.MaxPlayers = 20
	}
	if cfg.GameVersion == "" {
		cfg.GameVersion = "1.40.4.2"
	}
	if cfg.MapCycleMin <= 0 {
		cfg.MapCycleMin = 30
	}

	r := &Responder{
		cfg:       cfg,
		startTime: time.Now(),
	}
	r.syncFakePlayersLocked()
	return r
}

// IsA2SQuery checks if the incoming UDP payload starts with Valve's 0xFFFFFFFF header.
func IsA2SQuery(pkt []byte) bool {
	if len(pkt) < 5 {
		return false
	}
	return pkt[0] == 0xFF && pkt[1] == 0xFF && pkt[2] == 0xFF && pkt[3] == 0xFF
}

// HandleQuery processes A2S_INFO, A2S_PLAYER, and A2S_RULES queries.
func (r *Responder) HandleQuery(pkt []byte) []byte {
	if len(pkt) < 5 {
		return nil
	}
	switch pkt[4] {
	case ReqA2SInfo:
		if !bytes.HasPrefix(pkt, infoQueryPrefix) {
			return nil
		}
		return r.BuildA2SInfo()
	case ReqA2SPlayer:
		if len(pkt) >= 9 {
			token := binary.LittleEndian.Uint32(pkt[5:9])
			if r.verifyChallenge(token) {
				return r.BuildA2SPlayer()
			}
		}
		return r.BuildChallenge()
	case ReqA2SRules:
		return r.BuildChallenge()
	default:
		return nil
	}
}

func (r *Responder) verifyChallenge(token uint32) bool {
	if token == 0 || token == 0xFFFFFFFF {
		return false
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	now := time.Now()
	for _, slot := range r.challenges {
		if slot.token == token && now.Sub(slot.issued) <= challengeTTL {
			return true
		}
	}
	return false
}

func (r *Responder) currentMap() string {
	elapsedMin := int(time.Since(r.startTime).Minutes())
	idx := (elapsedMin / r.cfg.MapCycleMin) % len(r.cfg.Maps)
	return r.cfg.Maps[idx]
}

// dynamicPlayerCount simulates realistic Asia-Pacific peak/off-peak player activity curve.
func (r *Responder) dynamicPlayerCount() int {
	hour := time.Now().Hour()
	ratio := 0.5 + 0.42*math.Sin(float64(hour-13)*math.Pi/12.0)
	target := int(math.Round(ratio * float64(r.cfg.MaxPlayers-2)))
	if target < 2 {
		target = 2
	}
	if target > int(r.cfg.MaxPlayers)-1 {
		target = int(r.cfg.MaxPlayers) - 1
	}
	if target > len(defaultPlayerPool) {
		target = len(defaultPlayerPool)
	}
	return target
}

func (r *Responder) syncFakePlayersLocked() {
	target := r.dynamicPlayerCount()
	if len(r.players) > target {
		r.players = r.players[:target]
		return
	}
	if len(r.players) < target {
		used := make(map[string]struct{}, len(r.players))
		for _, p := range r.players {
			used[p.Name] = struct{}{}
		}
		perm := rand.Perm(len(defaultPlayerPool))
		now := time.Now()
		for _, idx := range perm {
			if len(r.players) >= target {
				break
			}
			name := defaultPlayerPool[idx]
			if _, ok := used[name]; ok {
				continue
			}
			r.players = append(r.players, fakePlayer{
				Name:     name,
				Score:    int32(rand.Intn(28) + 2),
				JoinedAt: now.Add(-time.Duration(rand.Intn(2400)+120) * time.Second),
			})
		}
	}
}

// BuildA2SInfo constructs a byte-accurate Valve A2S_INFO (0x49) packet for CS2.
func (r *Responder) BuildA2SInfo() []byte {
	r.mu.Lock()
	defer r.mu.Unlock()

	r.syncFakePlayersLocked()
	playerCount := byte(len(r.players))
	var buf bytes.Buffer

	buf.Write([]byte{0xFF, 0xFF, 0xFF, 0xFF, RespA2SInfo})
	buf.WriteByte(SourceProtocolVer)
	buf.WriteString(r.cfg.ServerName)
	buf.WriteByte(0x00)
	buf.WriteString(r.currentMap())
	buf.WriteByte(0x00)
	buf.WriteString("csgo")
	buf.WriteByte(0x00)
	buf.WriteString("Counter-Strike 2")
	buf.WriteByte(0x00)
	_ = binary.Write(&buf, binary.LittleEndian, CS2AppID)
	buf.WriteByte(playerCount)
	buf.WriteByte(r.cfg.MaxPlayers)
	buf.WriteByte(0x00)
	buf.WriteByte('d')
	buf.WriteByte('l')
	buf.WriteByte(0x00)
	buf.WriteByte(0x01)
	buf.WriteString(r.cfg.GameVersion)
	buf.WriteByte(0x00)
	buf.WriteByte(0x00)

	return buf.Bytes()
}

// BuildA2SPlayer constructs a valid Valve A2S_PLAYER (0x44) packet synced with A2S_INFO.
func (r *Responder) BuildA2SPlayer() []byte {
	r.mu.Lock()
	defer r.mu.Unlock()

	r.syncFakePlayersLocked()

	var buf bytes.Buffer
	buf.Write([]byte{0xFF, 0xFF, 0xFF, 0xFF, RespA2SPlayer})
	buf.WriteByte(byte(len(r.players)))

	now := time.Now()
	for idx, p := range r.players {
		buf.WriteByte(byte(idx))
		buf.WriteString(p.Name)
		buf.WriteByte(0x00)
		_ = binary.Write(&buf, binary.LittleEndian, p.Score)
		duration := float32(now.Sub(p.JoinedAt).Seconds())
		_ = binary.Write(&buf, binary.LittleEndian, duration)
	}
	return buf.Bytes()
}

// BuildChallenge constructs and records a standard Valve S2C_CHALLENGE (0x41) response.
func (r *Responder) BuildChallenge() []byte {
	token := rand.Uint32()
	if token == 0 || token == 0xFFFFFFFF {
		token = 0x1337cafe
	}
	r.mu.Lock()
	r.challenges[r.cursor] = challengeSlot{token: token, issued: time.Now()}
	r.cursor = (r.cursor + 1) % challengeSlots
	r.mu.Unlock()

	resp := make([]byte, 9)
	resp[0], resp[1], resp[2], resp[3] = 0xFF, 0xFF, 0xFF, 0xFF
	resp[4] = RespChallenge
	binary.LittleEndian.PutUint32(resp[5:9], token)
	return resp
}
