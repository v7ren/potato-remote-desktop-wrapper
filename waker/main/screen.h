#pragma once
#include <stddef.h>
#include <stdint.h>

/* RGB565 */
#define SCREEN_WHITE 0xFFFF
#define SCREEN_GREEN 0x07E0
#define SCREEN_YELLOW 0xFFE0
#define SCREEN_RED 0xF800
#define SCREEN_CYAN 0x07FF

void screen_start(void);
void screen_status(const char *word, uint16_t color);
void screen_info(int line, const char *fmt, ...);
void screen_event(const char *fmt, ...);
size_t screen_log(char *out, size_t cap);
