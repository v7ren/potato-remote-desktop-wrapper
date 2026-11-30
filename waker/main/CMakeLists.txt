idf_component_register(
    SRCS "main.c" "screen.c"
    INCLUDE_DIRS "."
    REQUIRES microlink nvs_flash esp_wifi esp_netif esp_event lwip esp_driver_spi esp_driver_gpio esp_timer
)
