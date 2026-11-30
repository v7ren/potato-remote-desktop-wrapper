cmake_minimum_required(VERSION 3.16)

# MicroLink (unofficial Tailscale client for ESP32): https://github.com/CamM2325/microlink
# Point MICROLINK_DIR at a checkout of it.
if(NOT DEFINED ENV{MICROLINK_DIR})
    message(FATAL_ERROR "set MICROLINK_DIR to a MicroLink checkout")
endif()
set(EXTRA_COMPONENT_DIRS "$ENV{MICROLINK_DIR}/components")

# Your Wi-Fi, never committed (copy sdkconfig.credentials.example). Defaults only apply when
# sdkconfig is created: delete sdkconfig after editing it.
set(SDKCONFIG_DEFAULTS "sdkconfig.defaults")
if(EXISTS "${CMAKE_CURRENT_LIST_DIR}/sdkconfig.credentials")
    list(APPEND SDKCONFIG_DEFAULTS "sdkconfig.credentials")
endif()

include($ENV{IDF_PATH}/tools/cmake/project.cmake)
project(solinear_waker)
