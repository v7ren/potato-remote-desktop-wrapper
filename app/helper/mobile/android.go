//go:build android

package mobile

// Android denies apps net.Interfaces and /etc/resolv.conf: Tailscale's fallbacks (one synthetic interface, Android DNS).
// shortcut: no Java-backed interface list, so Wi-Fi <-> mobile switches are seen late; register one if that bites.
import _ "tailscale.com/feature/androidbin"
