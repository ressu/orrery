# Optional Klipper/Kalico extras module for Orrery.
#
# Symlink into ~/klipper/klippy/extras/orrery.py and enable with `[orrery]` in printer.cfg.
# Exposes:
# - `orrery` printer object status (`homing`, `display_activity`)
# - `orrery/led_info` and `orrery/set_led` webhooks endpoints for silent LED updates

import logging


class OrreryHelper:
    def __init__(self, config):
        self.printer = config.get_printer()
        self.debounce = config.getfloat("display_activity_debounce", 1.0, minval=0.1)
        self.homing = False
        self.display_activity = 0.0
        self._last_activity_sent = -1.0

        self.printer.register_event_handler("homing:home_rails_begin", self._handle_home_begin)
        self.printer.register_event_handler("homing:home_rails_end", self._handle_home_end)
        self.printer.register_event_handler("klippy:ready", self._handle_ready)

        webhooks = self.printer.lookup_object("webhooks")
        webhooks.register_endpoint("orrery/led_info", self._handle_led_info)
        webhooks.register_endpoint("orrery/set_led", self._handle_set_led)

    def _handle_ready(self):
        display = self.printer.lookup_object("display", None)
        menu = getattr(display, "menu", None) if display is not None else None
        if menu is not None and hasattr(menu, "key_event"):
            orig_key_event = menu.key_event

            def wrapped_key_event(key, eventtime):
                if self._last_activity_sent < 0.0 or (eventtime - self._last_activity_sent) >= self.debounce:
                    self._last_activity_sent = eventtime
                    self.display_activity = eventtime
                return orig_key_event(key, eventtime)

            menu.key_event = wrapped_key_event

    def _handle_home_begin(self, homing_state, rails):
        self.homing = True

    def _handle_home_end(self, homing_state, rails):
        self.homing = False

    def get_status(self, eventtime=None):
        return {
            "homing": self.homing,
            "display_activity": self.display_activity,
        }

    def _lookup_led_helper(self, led_name, web_request):
        obj = self.printer.lookup_object(led_name, None)
        if obj is None or not hasattr(obj, "led_helper"):
            raise web_request.error("Unknown Klipper LED object: %s" % (led_name,))
        return obj.led_helper

    def _handle_led_info(self, web_request):
        led_name = web_request.get_str("led")
        helper = self._lookup_led_helper(led_name, web_request)
        web_request.send({"led": led_name, "count": helper.led_count})

    def _handle_set_led(self, web_request):
        led_name = web_request.get_str("led")
        updates = web_request.get("updates")
        if not isinstance(updates, list):
            raise web_request.error("updates must be a list")
        helper = self._lookup_led_helper(led_name, web_request)
        for item in updates:
            if not isinstance(item, dict):
                raise web_request.error("each update must be an object")
            start = int(item.get("start", 0))
            stop = int(item.get("stop", helper.led_count))
            color = item.get("color")
            if not isinstance(color, (list, tuple)) or len(color) < 3:
                raise web_request.error("color must be [r, g, b] or [r, g, b, w]")
            rgba = (
                max(0.0, min(1.0, float(color[0]))),
                max(0.0, min(1.0, float(color[1]))),
                max(0.0, min(1.0, float(color[2]))),
                max(0.0, min(1.0, float(color[3]))) if len(color) > 3 else 0.0,
            )
            clamped_start = max(0, start)
            clamped_stop = min(helper.led_count, stop)
            for idx in range(clamped_start, clamped_stop):
                helper._set_color(idx + 1, rgba)
        try:
            helper._check_transmit(None)
        except Exception as e:
            logging.exception("orrery: failed to transmit LED update for %s", led_name)
            raise web_request.error("LED transmit failed: %s" % (e,))
        web_request.send({"ok": True})


def load_config(config):
    return OrreryHelper(config)
