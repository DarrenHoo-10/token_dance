// Command backfill-nex-user links existing TokenDance users to nex_user IDs
// by decrypting users.email_ciphertext in memory and matching against an
// email -> nex_user_id mapping file (JSON object or CSV).
//
// Safe by default: runs in --dry-run=true mode until explicitly passed --dry-run=false.
package main

import (
	"context"
	"encoding/csv"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"log"
	"os"
	"strings"
	"time"

	"tokendance/internal/config"
	"tokendance/internal/crypto"
	"tokendance/internal/store/mysql"
)

type report struct {
	DryRun      bool     `json:"dryRun"`
	Scanned     int      `json:"scanned"`
	AlreadySet  int      `json:"alreadySet"`
	Matched     int      `json:"matched"`
	Updated     int      `json:"updated"`
	Unmatched   int      `json:"unmatched"`
	DecryptFail int      `json:"decryptFail"`
	Conflicts   []string `json:"conflicts,omitempty"`
}

func loadEmailMapping(path string) (map[string]string, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	trimmed := strings.TrimSpace(string(raw))
	out := make(map[string]string)
	if strings.HasPrefix(trimmed, "{") {
		var m map[string]string
		if err := json.Unmarshal(raw, &m); err != nil {
			return nil, fmt.Errorf("parse JSON mapping: %w", err)
		}
		for email, nexID := range m {
			e := strings.ToLower(strings.TrimSpace(email))
			id := strings.TrimSpace(nexID)
			if e != "" && id != "" {
				out[e] = id
			}
		}
		return out, nil
	}
	if strings.HasPrefix(trimmed, "[") {
		var rows []struct {
			Email     string `json:"email"`
			NexUserID string `json:"nexUserId"`
			UserID    string `json:"userId"`
		}
		if err := json.Unmarshal(raw, &rows); err != nil {
			return nil, fmt.Errorf("parse JSON array mapping: %w", err)
		}
		for _, r := range rows {
			e := strings.ToLower(strings.TrimSpace(r.Email))
			id := strings.TrimSpace(r.NexUserID)
			if id == "" {
				id = strings.TrimSpace(r.UserID)
			}
			if e != "" && id != "" {
				out[e] = id
			}
		}
		return out, nil
	}

	reader := csv.NewReader(strings.NewReader(trimmed))
	for {
		rec, err := reader.Read()
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, fmt.Errorf("parse CSV mapping: %w", err)
		}
		if len(rec) < 2 {
			continue
		}
		e := strings.ToLower(strings.TrimSpace(rec[0]))
		id := strings.TrimSpace(rec[1])
		if e == "email" || e == "" || id == "" {
			continue
		}
		out[e] = id
	}
	return out, nil
}

func decryptEmail(cipher *crypto.AEADCipher, ciphertext []byte) (string, error) {
	if len(ciphertext) == 0 {
		return "", fmt.Errorf("empty ciphertext")
	}
	plain, err := cipher.Decrypt(ciphertext, nil)
	if err != nil {
		return "", err
	}
	return strings.ToLower(strings.TrimSpace(string(plain))), nil
}

func main() {
	dryRun := flag.Bool("dry-run", true, "preview updates without writing to MySQL")
	mappingPath := flag.String("mapping-file", "", "path to email -> nex_user_id mapping file (JSON object/array or CSV)")
	timeout := flag.Duration("timeout", 2*time.Minute, "overall execution timeout")
	flag.Parse()

	if strings.TrimSpace(*mappingPath) == "" {
		log.Fatal("--mapping-file is required")
	}

	cfg, err := config.LoadFromEnv()
	if err != nil {
		log.Fatalf("load config: %v", err)
	}
	if cfg.MySQLDSN == "" {
		log.Fatal("TOKENDANCE_MYSQL_DSN or TOKENDANCE_MYSQL_DSN_FILE is required")
	}
	aeadCipher, err := crypto.NewAEADCipherKeyring(cfg.AEADKeys.Keys, cfg.AEADKeys.CurrentVersion)
	if err != nil {
		log.Fatalf("init AEAD cipher keyring: %v", err)
	}
	emailToNexID, err := loadEmailMapping(*mappingPath)
	if err != nil {
		log.Fatalf("load mapping file: %v", err)
	}

	db, err := mysql.OpenDB(cfg.MySQLDSN, mysql.DefaultDBConfig())
	if err != nil {
		log.Fatalf("open mysql: %v", err)
	}
	defer db.Close()

	ctx, cancel := context.WithTimeout(context.Background(), *timeout)
	defer cancel()

	// Load already-bound nex_user_id set to detect duplicates before updating.
	boundNexToUser := make(map[string]string)
	boundRows, err := db.QueryContext(ctx, `SELECT user_id, nex_user_id FROM users WHERE nex_user_id IS NOT NULL`)
	if err != nil {
		log.Fatalf("query existing nex_user_id bindings: %v", err)
	}
	for boundRows.Next() {
		var uid, nexID string
		if err := boundRows.Scan(&uid, &nexID); err != nil {
			boundRows.Close()
			log.Fatalf("scan existing binding: %v", err)
		}
		boundNexToUser[nexID] = uid
	}
	boundRows.Close()

	rows, err := db.QueryContext(ctx, `
		SELECT user_id, nex_user_id, email_ciphertext
		FROM users
		WHERE account_status <> 'deleted'
		ORDER BY created_at ASC, user_id ASC`)
	if err != nil {
		log.Fatalf("query users: %v", err)
	}
	defer rows.Close()

	type candidate struct {
		userID    string
		nexUserID string
	}
	var updates []candidate
	rep := report{DryRun: *dryRun}

	for rows.Next() {
		var userID string
		var existingNexID *string
		var emailCipher []byte
		if err := rows.Scan(&userID, &existingNexID, &emailCipher); err != nil {
			log.Fatalf("scan user: %v", err)
		}
		rep.Scanned++
		if existingNexID != nil && *existingNexID != "" {
			rep.AlreadySet++
			continue
		}
		email, err := decryptEmail(aeadCipher, emailCipher)
		if err != nil {
			rep.DecryptFail++
			continue
		}
		nexID, ok := emailToNexID[email]
		if !ok {
			rep.Unmatched++
			continue
		}
		if owner, taken := boundNexToUser[nexID]; taken && owner != userID {
			rep.Conflicts = append(rep.Conflicts, fmt.Sprintf("user=%s nex_user_id=%s already_bound_to=%s", userID, nexID, owner))
			continue
		}
		boundNexToUser[nexID] = userID
		rep.Matched++
		updates = append(updates, candidate{userID: userID, nexUserID: nexID})
	}
	if err := rows.Err(); err != nil {
		log.Fatalf("iterate users: %v", err)
	}

	if !*dryRun {
		now := time.Now().UTC()
		for _, item := range updates {
			res, err := db.ExecContext(ctx, `
				UPDATE users
				SET nex_user_id = ?, updated_at = ?
				WHERE user_id = ? AND nex_user_id IS NULL`,
				item.nexUserID, now, item.userID,
			)
			if err != nil {
				rep.Conflicts = append(rep.Conflicts, fmt.Sprintf("update failed user=%s nex_user_id=%s: %v", item.userID, item.nexUserID, err))
				continue
			}
			if n, _ := res.RowsAffected(); n == 1 {
				rep.Updated++
			}
		}
	}

	encoded, _ := json.MarshalIndent(rep, "", "  ")
	fmt.Println(string(encoded))
}
