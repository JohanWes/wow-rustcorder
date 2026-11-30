/* A virtual pointer for wlroots compositors, built and run by qa.sh.
 *
 * vptr WIDTH HEIGHT COMMAND...
 *   m X Y   move to X,Y        s MS   wait MS milliseconds
 *   d / u   left button down/up
 *   D / U   right button down/up
 *   w N     scroll N steps down (negative: up)
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include "vptr-protocol.h"

#define LEFT 0x110
#define RIGHT 0x111

static struct zwlr_virtual_pointer_manager_v1 *manager;

static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version) {
  if (!strcmp(interface, zwlr_virtual_pointer_manager_v1_interface.name))
    manager = wl_registry_bind(registry, name,
                               &zwlr_virtual_pointer_manager_v1_interface, 1);
}

static void global_remove(void *data, struct wl_registry *registry,
                          uint32_t name) {}

static const struct wl_registry_listener listener = {global, global_remove};

static uint32_t now(void) {
  struct timespec time;
  clock_gettime(CLOCK_MONOTONIC, &time);
  return time.tv_sec * 1000 + time.tv_nsec / 1000000;
}

int main(int argc, char **argv) {
  if (argc < 3) {
    fprintf(stderr, "usage: vptr WIDTH HEIGHT COMMAND...\n");
    return 2;
  }
  struct wl_display *display = wl_display_connect(NULL);
  if (!display) {
    fprintf(stderr, "vptr: no Wayland display\n");
    return 1;
  }
  wl_registry_add_listener(wl_display_get_registry(display), &listener, NULL);
  wl_display_roundtrip(display);
  if (!manager) {
    fprintf(stderr, "vptr: the compositor has no virtual pointer manager\n");
    return 1;
  }
  struct zwlr_virtual_pointer_v1 *pointer =
      zwlr_virtual_pointer_manager_v1_create_virtual_pointer(manager, NULL);
  /* Give clients a moment to see the seat's new pointer. */
  wl_display_roundtrip(display);
  usleep(80000);

  int width = atoi(argv[1]), height = atoi(argv[2]);
  for (int i = 3; i < argc; i++) {
    const char *command = argv[i];
    int values = !strcmp(command, "m")                             ? 2
                 : !strcmp(command, "s") || !strcmp(command, "w") ? 1
                                                                  : 0;
    if (i + values >= argc) {
      fprintf(stderr, "vptr: %s needs %d value(s)\n", command, values);
      return 2;
    }
    if (!strcmp(command, "m")) {
      zwlr_virtual_pointer_v1_motion_absolute(pointer, now(), atoi(argv[i + 1]),
                                              atoi(argv[i + 2]), width, height);
    } else if (!strcmp(command, "s")) {
      wl_display_flush(display);
      usleep(atoi(argv[i + 1]) * 1000);
      i += values;
      continue;
    } else if (!strcmp(command, "w")) {
      zwlr_virtual_pointer_v1_axis(pointer, now(),
                                   WL_POINTER_AXIS_VERTICAL_SCROLL,
                                   wl_fixed_from_int(atoi(argv[i + 1]) * 15));
    } else if (strlen(command) == 1 && strchr("duDU", command[0])) {
      zwlr_virtual_pointer_v1_button(
          pointer, now(), strchr("du", command[0]) ? LEFT : RIGHT,
          strchr("dD", command[0]) ? WL_POINTER_BUTTON_STATE_PRESSED
                                   : WL_POINTER_BUTTON_STATE_RELEASED);
    } else {
      fprintf(stderr, "vptr: unknown command %s\n", command);
      return 2;
    }
    i += values;
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_flush(display);
  }
  wl_display_roundtrip(display);
  usleep(150000);
  return 0;
}
