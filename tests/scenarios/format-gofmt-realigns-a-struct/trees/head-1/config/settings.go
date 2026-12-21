package config

import "time"

// Settings configures the mail relay.
type Settings struct {
	Listen               string
	Hostname             string
	MaxSize              int64
	ReadTimeout          time.Duration
	RelayHosts           []string
	MaxRecipientsPerMail int
}

// Defaults returns settings that accept mail on the submission port.
func Defaults() Settings {
	return Settings{
		Listen:               ":587",
		Hostname:             "localhost",
		MaxSize:              25 << 20,
		ReadTimeout:          time.Minute,
		MaxRecipientsPerMail: 100,
	}
}
