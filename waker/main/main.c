/**
 * Solinear Waker: an always-on ESP32 on the home network that wakes sleeping PCs for Solinear.
 *
 * It joins the owner's tailnet (MicroLink) and listens on UDP 9 there. A message
 *     wake AA:BB:CC:DD:EE:FF
 * makes it broadcast a Wake-on-LAN magic packet for that MAC on its own Wi-Fi network, and it
 * answers "ok". "ping" answers "solinear-waker 2", "log" the last events. Anything else answers "bad".
 * Hosts send "here <lan-ip> <name> [client]" every minute and "bye sleep|off"; "state" lists them.
 * The screen shows the same: status, tailnet address, peers and the last events (screen.c).
 * Only tailnet peers can reach the port, so the tailnet (and its ACLs) is the lock.
 */

#include <string.h>
#include <stdio.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "freertos/event_groups.h"
#include "esp_wifi.h"
#include "esp_event.h"
#include "esp_log.h"
#include "esp_netif.h"
#include "esp_timer.h"
#include "nvs_flash.h"
#include "lwip/sockets.h"
#include "lwip/etharp.h"
#include "lwip/tcpip.h"
#include "esp_netif_net_stack.h"
#include "qrcode.h"

#include "microlink.h"
#include "ml_config_httpd.h" /* NVS Wi-Fi override */
#include "screen.h"

static const char *TAG = "waker";

#define WAKE_PORT 9

static char wifi_ssid[33] = CONFIG_ML_WIFI_SSID;
static char wifi_password[65] = CONFIG_ML_WIFI_PASSWORD;
static EventGroupHandle_t wifi_events;
#define WIFI_UP BIT0
static esp_netif_t *sta;
static microlink_t *ml;

/* "AA:BB:CC:DD:EE:FF" or with '-' */
static bool parse_mac(const char *s, uint8_t mac[6]) {
    unsigned v[6];
    char sep[5];
    if (sscanf(s, "%2x%c%2x%c%2x%c%2x%c%2x%c%2x", &v[0], &sep[0], &v[1], &sep[1], &v[2], &sep[2],
               &v[3], &sep[3], &v[4], &sep[4], &v[5]) != 11) {
        return false;
    }
    for (int i = 0; i < 5; i++) {
        if (sep[i] != ':' && sep[i] != '-') return false;
    }
    for (int i = 0; i < 6; i++) mac[i] = (uint8_t)v[i];
    return true;
}

/* Magic packet: 6 x 0xFF, then the MAC 16 times. Sent to the limited and the subnet broadcast,
 * on ports 9 and 7, three times: cheap, and Wi-Fi drops broadcasts. */
static int send_magic(const uint8_t mac[6]) {
    uint8_t pkt[102];
    memset(pkt, 0xFF, 6);
    for (int i = 0; i < 16; i++) memcpy(pkt + 6 + i * 6, mac, 6);

    int s = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (s < 0) return 0;
    int yes = 1;
    setsockopt(s, SOL_SOCKET, SO_BROADCAST, &yes, sizeof(yes));

    uint32_t targets[2] = {htonl(INADDR_BROADCAST), 0};
    esp_netif_ip_info_t ip;
    if (esp_netif_get_ip_info(sta, &ip) == ESP_OK) {
        targets[1] = ip.ip.addr | ~ip.netmask.addr;
    }
    int sent = 0;
    for (int round = 0; round < 3; round++) {
        for (int t = 0; t < 2; t++) {
            if (!targets[t]) continue;
            for (int p = 0; p < 2; p++) {
                struct sockaddr_in to = {.sin_family = AF_INET, .sin_port = htons(p ? 7 : 9),
                                         .sin_addr.s_addr = targets[t]};
                if (sendto(s, pkt, sizeof(pkt), 0, (struct sockaddr *)&to, sizeof(to)) == sizeof(pkt)) sent++;
            }
        }
        vTaskDelay(pdMS_TO_TICKS(100));
    }
    close(s);
    return sent;
}

/* The hosts that said "here": 8 entries keyed by tailnet IP; times are esp_timer microseconds (0 = never). */
#define HOSTS 8
#define FRESH_US 150000000LL
typedef struct {
    uint32_t tip, lan; /* tailnet IP (as given to the UDP callback), LAN IP (network order) */
    char name[16], client[28];
    int64_t seen, bye, client_since;
    bool bye_off;
    int8_t arp; /* -1 not asked yet, 0 no answer, 1 answered */
    int8_t last; /* last logged state, to log only changes */
} host_t;
static host_t hosts[HOSTS];
enum { ST_ON, ST_SLEEP, ST_OFF, ST_QUIET, ST_GONE };
static const char *const ST_NAME[] = {"on", "sleep", "off", "quiet", "gone"};

static int host_state(const host_t *h, int64_t now) {
    if (h->bye > h->seen) return h->bye_off ? ST_OFF : ST_SLEEP;
    if (now - h->seen < FRESH_US) return ST_ON;
    return h->arp == 0 ? ST_GONE : ST_QUIET;
}

static host_t *host_get(uint32_t tip, bool create) {
    host_t *free_h = NULL;
    for (int i = 0; i < HOSTS; i++) {
        if (hosts[i].tip == tip && hosts[i].seen + hosts[i].bye) return &hosts[i];
        if (!free_h && !(hosts[i].seen + hosts[i].bye)) free_h = &hosts[i];
    }
    if (!create || !free_h) return NULL;
    memset(free_h, 0, sizeof(*free_h));
    free_h->tip = tip;
    free_h->arp = -1;
    free_h->last = -1;
    return free_h;
}

static void host_note(host_t *h) { /* log a state change, not every heartbeat */
    int st = host_state(h, esp_timer_get_time());
    if (st != h->last) screen_event("%.10s %s", h->name, ST_NAME[st]);
    h->last = st;
}

/* in the tcpip thread: lwIP's ARP table is not thread-safe */
static void arp_ask(void *arg) {
    host_t *h = arg;
    ip4_addr_t ip = {.addr = h->lan};
    etharp_request(esp_netif_get_netif_impl(sta), &ip);
}
static void arp_read(void *arg) {
    host_t *h = arg;
    ip4_addr_t ip = {.addr = h->lan};
    struct eth_addr *e;
    const ip4_addr_t *i;
    h->arp = etharp_find_addr(esp_netif_get_netif_impl(sta), &ip, &e, &i) >= 0;
}

/* main loop: ARP the hosts that went silent without a goodbye (never in the UDP callback) */
static void check_silent(void) {
    int64_t now = esp_timer_get_time();
    host_t *ask[HOSTS];
    int n = 0;
    for (int i = 0; i < HOSTS; i++) {
        host_t *h = &hosts[i];
        if ((h->seen || h->bye) && h->lan && h->bye <= h->seen && now - h->seen >= FRESH_US) ask[n++] = h;
    }
    for (int i = 0; i < n; i++) tcpip_callback(arp_ask, ask[i]);
    if (!n) return;
    vTaskDelay(pdMS_TO_TICKS(500));
    for (int i = 0; i < n; i++) tcpip_callback(arp_read, ask[i]);
    vTaskDelay(pdMS_TO_TICKS(100));
    for (int i = 0; i < n; i++) host_note(ask[i]);
}

/* screen line 1: "REN-PC: Pixel 8 12m" for the first host that has a streaming client, else the peers line */
static void info_line(void) {
    int64_t now = esp_timer_get_time();
    for (int i = 0; i < HOSTS; i++) {
        host_t *h = &hosts[i];
        if (h->client[0] && host_state(h, now) == ST_ON) {
            screen_info(1, "%.9s: %.9s %dm", h->name, h->client, (int)((now - h->client_since) / 60000000));
            return;
        }
    }
    screen_info(1, "%d peers  %luK free", microlink_get_peer_count(ml), (unsigned long)esp_get_free_heap_size() / 1024);
}

/* "here <lan-ip> <name> [client...]" or "bye sleep|off" */
static bool host_msg(uint32_t src_ip, const char *msg) {
    int64_t now = esp_timer_get_time();
    if (strncmp(msg, "bye ", 4) == 0) {
        host_t *h = host_get(src_ip, false);
        if (!h || (strcmp(msg + 4, "sleep") && strcmp(msg + 4, "off"))) return false;
        h->bye = now;
        h->bye_off = msg[4] == 'o';
        host_note(h);
        return true;
    }
    char ip[16], name[16], client[28] = "";
    int used = 0;
    if (sscanf(msg, "here %15s %15s%n", ip, name, &used) < 2) return false;
    uint32_t lan;
    if (inet_pton(AF_INET, ip, &lan) != 1) return false;
    if (msg[used] == ' ') snprintf(client, sizeof(client), "%s", msg + used + 1);
    host_t *h = host_get(src_ip, true);
    if (!h) return false; /* table full */
    h->lan = lan;
    h->seen = now;
    h->arp = -1;
    snprintf(h->name, sizeof(h->name), "%s", name);
    if (strcmp(h->client, client)) {
        snprintf(h->client, sizeof(h->client), "%s", client);
        h->client_since = now;
        screen_event("%.8s: %.10s", h->name, client[0] ? client : "no client");
    }
    host_note(h);
    return true;
}

/* a tailnet peer's short name ("android-pixel-8", "ren"), else its address */
static void peer_name(uint32_t ip, char *out, size_t cap) {
    microlink_ip_to_str(ip, out);
    microlink_peer_info_t p;
    for (int i = 0; i < microlink_get_peer_count(ml); i++) {
        if (microlink_get_peer_info(ml, i, &p) == ESP_OK && p.vpn_ip == ip && p.hostname[0]) {
            snprintf(out, cap, "%.*s", (int)strcspn(p.hostname, "."), p.hostname);
            return;
        }
    }
}

static void on_udp(microlink_udp_socket_t *sock, uint32_t src_ip, uint16_t src_port,
                   const uint8_t *data, size_t len, void *arg) {
    static int64_t last_wake_us;
    static uint8_t last_mac[6];
    char msg[96];
    size_t n = len < sizeof(msg) - 1 ? len : sizeof(msg) - 1;
    memcpy(msg, data, n);
    msg[n] = '\0';
    while (n && (msg[n - 1] == '\n' || msg[n - 1] == '\r')) msg[--n] = '\0';

    char from[24];
    peer_name(src_ip, from, sizeof(from));
    const char *reply = "bad";
    uint8_t mac[6];
    static char log[256];
    if (strcmp(msg, "ping") == 0) {
        reply = "solinear-waker 2";
        screen_event("ping from %.15s", from);
    } else if (strncmp(msg, "here ", 5) == 0 || strncmp(msg, "bye ", 4) == 0) {
        reply = host_msg(src_ip, msg) ? "ok" : "bad";
    } else if (strcmp(msg, "state") == 0) {
        static char st[512];
        int64_t now = esp_timer_get_time();
        size_t len = 0;
        st[0] = 0;
        for (int i = 0; i < HOSTS; i++) {
            host_t *h = &hosts[i];
            if (!(h->seen || h->bye)) continue;
            int s = host_state(h, now);
            char ip[16];
            microlink_ip_to_str(h->tip, ip);
            int64_t since = now - (s == ST_SLEEP || s == ST_OFF ? h->bye : h->seen);
            len += snprintf(st + len, sizeof(st) - len, "%s %s %d%s\n", ip, ST_NAME[s], (int)(since / 1000000),
                            s >= ST_QUIET && h->arp >= 0 ? (h->arp ? " arp=1" : " arp=0") : "");
            if (len >= sizeof(st)) len = sizeof(st) - 1;
        }
        reply = len ? st : "\n"; /* no hosts yet */
    } else if (strcmp(msg, "log") == 0) {
        int64_t s = esp_timer_get_time() / 1000000;
        int n = snprintf(log, sizeof(log), "up %dh%02dm\n", (int)(s / 3600), (int)(s / 60 % 60));
        screen_log(log + n, sizeof(log) - n);
        reply = log;
        screen_event("log read by %.13s", from);
    } else if (strncmp(msg, "wake ", 5) == 0 && parse_mac(msg + 5, mac)) {
        int64_t now = esp_timer_get_time();
        if (now - last_wake_us < 1000000 && memcmp(mac, last_mac, 6) == 0) {
            reply = "busy"; /* the same card once a second is plenty (each of a PC's cards gets its own) */
        } else {
            last_wake_us = now;
            memcpy(last_mac, mac, 6);
            /* "wake <mac> <pc name>": the name is optional, for the screen */
            const char *pc = strlen(msg) > 23 ? msg + 23 : "a PC";
            screen_status("WAKING", SCREEN_CYAN);
            screen_event("%.10s asks:wake %.8s", from, pc);
            screen_event("magic pkt %02X%02X%02X%02X%02X%02X", mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
            int sent = send_magic(mac);
            reply = sent ? "ok" : "fail";
            if (sent) screen_event("sent %d pkts on LAN", sent);
            else screen_event("send FAILED (Wi-Fi?)");
            screen_status(sent ? "SENT" : "FAILED", sent ? SCREEN_GREEN : SCREEN_RED);
        }
    }
    if (strcmp(reply, "bad") == 0) screen_event("bad req from %.12s", from);
    if (strcmp(reply, "busy") == 0) screen_event("repeat ignored (1s)");
    microlink_udp_send(sock, src_ip, src_port, reply, strlen(reply));
}

static void on_state(microlink_t *h, microlink_state_t state, void *arg) {
    if (state == ML_STATE_CONNECTED) {
        char ip[16];
        microlink_ip_to_str(microlink_get_vpn_ip(h), ip);
        screen_status("READY", SCREEN_GREEN);
        screen_info(0, "%s", ip);
        screen_event("on tailnet");
    } else if (state == ML_STATE_NEEDS_LOGIN) {
        /* printed only on the USB console: whoever opens it first owns this device */
        char url[MICROLINK_AUTH_URL_MAX];
        if (microlink_get_auth_url(h, url, sizeof(url)) == ESP_OK) {
            printf("\nTo add this waker to your tailnet, open:\n\n    %s\n\n", url);
            esp_qrcode_config_t qr = ESP_QRCODE_CONFIG_DEFAULT();
            esp_qrcode_generate(&qr, url);
            screen_status("LOG IN", SCREEN_YELLOW);
            const char *u = strstr(url, "://") ? strstr(url, "://") + 3 : url; /* 2 x 26 columns */
            screen_info(0, "%.26s", u);
            screen_info(1, "%.26s", strlen(u) > 26 ? u + 26 : "");
        }
    } else if (state == ML_STATE_AUTH_FAILED) {
        ESP_LOGE(TAG, "the tailnet refused this device (key expired? turn off key expiry for it)");
        screen_status("AUTH FAIL", SCREEN_RED);
        screen_event("key expired? re-login");
    } else if (state == ML_STATE_RECONNECTING) {
        screen_status("RECONNECT", SCREEN_YELLOW);
        screen_event("tailnet reconnecting");
    }
}

static void on_wifi(void *arg, esp_event_base_t base, int32_t id, void *data) {
    if (base == WIFI_EVENT && (id == WIFI_EVENT_STA_START || id == WIFI_EVENT_STA_DISCONNECTED)) {
        if (id == WIFI_EVENT_STA_DISCONNECTED) {
            screen_event("Wi-Fi lost");
            vTaskDelay(pdMS_TO_TICKS(2000));
        }
        esp_wifi_connect();
    } else if (base == IP_EVENT && id == IP_EVENT_STA_GOT_IP) {
        ip_event_got_ip_t *e = data;
        ESP_LOGI(TAG, "Wi-Fi %s, IP " IPSTR, wifi_ssid, IP2STR(&e->ip_info.ip));
        screen_event("Wi-Fi " IPSTR, IP2STR(&e->ip_info.ip));
        xEventGroupSetBits(wifi_events, WIFI_UP);
    }
}

static void wifi_start(void) {
    wifi_events = xEventGroupCreate();
    ESP_ERROR_CHECK(esp_netif_init());
    ESP_ERROR_CHECK(esp_event_loop_create_default());
    sta = esp_netif_create_default_wifi_sta();
    wifi_init_config_t init = WIFI_INIT_CONFIG_DEFAULT();
    ESP_ERROR_CHECK(esp_wifi_init(&init));
    ESP_ERROR_CHECK(esp_event_handler_instance_register(WIFI_EVENT, ESP_EVENT_ANY_ID, on_wifi, NULL, NULL));
    ESP_ERROR_CHECK(esp_event_handler_instance_register(IP_EVENT, IP_EVENT_STA_GOT_IP, on_wifi, NULL, NULL));
    wifi_config_t cfg = {.sta = {.threshold.authmode = WIFI_AUTH_WPA2_PSK}};
    strncpy((char *)cfg.sta.ssid, wifi_ssid, sizeof(cfg.sta.ssid) - 1);
    strncpy((char *)cfg.sta.password, wifi_password, sizeof(cfg.sta.password) - 1);
    ESP_ERROR_CHECK(esp_wifi_set_mode(WIFI_MODE_STA));
    ESP_ERROR_CHECK(esp_wifi_set_config(WIFI_IF_STA, &cfg));
    ESP_ERROR_CHECK(esp_wifi_start());
    ESP_ERROR_CHECK(esp_wifi_set_ps(WIFI_PS_NONE)); /* answer within ms, not a DTIM later */
}

void app_main(void) {
    esp_err_t r = nvs_flash_init();
    if (r == ESP_ERR_NVS_NO_FREE_PAGES || r == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_ERROR_CHECK(nvs_flash_erase());
        r = nvs_flash_init();
    }
    ESP_ERROR_CHECK(r);
    ml_config_get_nvs_wifi(wifi_ssid, sizeof(wifi_ssid), wifi_password, sizeof(wifi_password));
    ESP_LOGI(TAG, "Solinear Waker, free heap %lu", (unsigned long)esp_get_free_heap_size());
    screen_start();
    screen_status("WI-FI...", SCREEN_YELLOW);
    screen_info(0, "%.26s", wifi_ssid);

    wifi_start();
    while (!(xEventGroupWaitBits(wifi_events, WIFI_UP, pdFALSE, pdTRUE, pdMS_TO_TICKS(10000)) & WIFI_UP)) {
        screen_status("NO WI-FI", SCREEN_RED);
        ESP_LOGW(TAG, "no Wi-Fi yet (%s): wrong password, or a 5 GHz-only network?", wifi_ssid);
    }

    microlink_config_t cfg = {
        .auth_key = CONFIG_ML_TAILSCALE_AUTH_KEY,
        .device_name = CONFIG_ML_DEVICE_NAME,
        .enable_derp = true,
        .enable_stun = true,
        .enable_disco = true,
        .max_peers = CONFIG_ML_MAX_PEERS,
    };
    screen_status("TAILNET...", SCREEN_YELLOW);
    ml = microlink_init(&cfg);
    if (!ml) {
        ESP_LOGE(TAG, "MicroLink init failed (out of memory?)");
        return;
    }
    microlink_set_state_callback(ml, on_state, NULL);
    ESP_ERROR_CHECK(microlink_start(ml));
    for (int t = 0; !microlink_is_connected(ml); t++) {
        vTaskDelay(pdMS_TO_TICKS(500));
        if (t % 20 == 19) { /* every 10 s, for a console opened late */
            ESP_LOGI(TAG, "not on the tailnet yet (state %d), free heap %lu", microlink_get_state(ml),
                     (unsigned long)esp_get_free_heap_size());
            if (microlink_get_state(ml) == ML_STATE_NEEDS_LOGIN) on_state(ml, ML_STATE_NEEDS_LOGIN, NULL);
        }
    }

    microlink_udp_socket_t *s = microlink_udp_create(ml, WAKE_PORT);
    if (!s) {
        ESP_LOGE(TAG, "no UDP socket on %d", WAKE_PORT);
        return;
    }
    microlink_udp_set_rx_callback(s, on_udp, NULL);
    ESP_LOGI(TAG, "listening for wake requests on tailnet UDP %d", WAKE_PORT);

    for (;;) {
        vTaskDelay(pdMS_TO_TICKS(10000));
        if (microlink_is_connected(ml)) screen_status("READY", SCREEN_GREEN);
        check_silent();
        info_line();
        ESP_LOGI(TAG, "%s, %d peers, free heap %lu (lowest %lu)",
                 microlink_is_connected(ml) ? "connected" : "reconnecting", microlink_get_peer_count(ml),
                 (unsigned long)esp_get_free_heap_size(), (unsigned long)esp_get_minimum_free_heap_size());
    }
}
