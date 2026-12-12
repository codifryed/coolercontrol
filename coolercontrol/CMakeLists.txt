cmake_minimum_required(VERSION 3.19)
project(coolercontrol LANGUAGES CXX)

find_package(Qt6 REQUIRED COMPONENTS Core Widgets WebEngineWidgets WebChannel
                                     DBus)

# This required Qt6.3+, and jammy is still 6.2: qt_standard_project_setup() 6.2
# version:
set(CMAKE_AUTOMOC ON)
set(CMAKE_AUTORCC ON)
set(CMAKE_AUTOUIC ON)

qt_add_executable(
  coolercontrol
  # WIN32 MACOSX_BUNDLE
  main.cpp
  dbus_listener.h
  desktop_text_scale.cpp
  desktop_text_scale.h
  notifier.cpp
  notifier.h
  main_window.cpp
  main_window.h
  address_wizard.cpp
  address_wizard.h
  connections.cpp
  connections.h
  ipc.cpp
  ipc.h
  sse_parser.cpp
  sse_parser.h
  translations.cpp
  translations.h
  tls_trust.cpp
  tls_trust.h
  origin_filter.cpp
  origin_filter.h
  portal_settings.cpp
  portal_settings.h
  system_palette.cpp
  system_palette.h)

target_link_libraries(
  coolercontrol PRIVATE Qt::Core Qt::Widgets Qt::WebEngineWidgets
                        Qt::WebChannel Qt::DBus)

# Resources:
set(cc_resource_files
    "icons/org.coolercontrol.CoolerControl.svg"
    "icons/org.coolercontrol.CoolerControl-symbolic.svg"
    "icons/org.coolercontrol.CoolerControl-alert-symbolic.svg")

qt_add_resources(
  coolercontrol "coolercontrol" PREFIX "/"
  # BASE "icons"
  FILES ${cc_resource_files})

# Notification icons from packaging/metadata, mapped to :/icons/*.png
set(cc_notification_icons
    "../packaging/metadata/alert-triggered.png"
    "../packaging/metadata/alert-resolved.png"
    "../packaging/metadata/alert-error.png"
    "../packaging/metadata/information.png"
    "../packaging/metadata/shutdown.png")

qt_add_resources(
  coolercontrol
  "notification_icons"
  PREFIX
  "/icons"
  BASE
  "../packaging/metadata"
  FILES
  ${cc_notification_icons})

include(GNUInstallDirs)

install(
  TARGETS coolercontrol
  BUNDLE DESTINATION .
  RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR}
  LIBRARY DESTINATION ${CMAKE_INSTALL_LIBDIR})

# requires Qt 6.3+ qt_generate_deploy_app_script( TARGET coolercontrol
# OUTPUT_SCRIPT deploy_script NO_UNSUPPORTED_PLATFORM_ERROR ) install(SCRIPT
# ${deploy_script})
