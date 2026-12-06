import unittest

import orrery


class FakeWebRequestError(Exception):
    pass


class FakeWebRequest:
    def __init__(self, params=None):
        self._params = params or {}
        self.sent = None

    def error(self, msg):
        return FakeWebRequestError(msg)

    def get_str(self, key):
        if key not in self._params or not isinstance(self._params[key], str):
            raise FakeWebRequestError(f"missing str {key}")
        return self._params[key]

    def get(self, key):
        if key not in self._params:
            raise FakeWebRequestError(f"missing {key}")
        return self._params[key]

    def send(self, data):
        self.sent = data


class FakeLEDHelper:
    def __init__(self, count):
        self.led_count = count
        self.led_state = [(0.0, 0.0, 0.0, 0.0)] * count
        self.transmits = 0

    def _set_color(self, index, color):
        self.led_state[index - 1] = color

    def _check_transmit(self, print_time=None):
        self.transmits += 1


class FakeLedObj:
    def __init__(self, count):
        self.led_helper = FakeLEDHelper(count)


class FakeMenu:
    def __init__(self):
        self.keys = []

    def key_event(self, key, eventtime):
        self.keys.append((key, eventtime))


class FakeDisplay:
    def __init__(self):
        self.menu = FakeMenu()


class FakeWebhooks:
    def __init__(self):
        self.endpoints = {}

    def register_endpoint(self, path, cb):
        self.endpoints[path] = cb


class FakePrinter:
    def __init__(self):
        self.handlers = {}
        self.objects = {"webhooks": FakeWebhooks()}

    def register_event_handler(self, event, cb):
        self.handlers.setdefault(event, []).append(cb)

    def emit(self, event, *args):
        for cb in self.handlers.get(event, []):
            cb(*args)

    def lookup_object(self, name, default=None):
        return self.objects.get(name, default)


class FakeConfig:
    def __init__(self, printer, debounce=1.0):
        self._printer = printer
        self._debounce = debounce

    def get_printer(self):
        return self._printer

    def getfloat(self, key, default, minval=None):
        return self._debounce


class FakeRail:
    def __init__(self, name):
        self._name = name

    def get_name(self):
        return self._name


class OrreryKlipperTests(unittest.TestCase):
    def test_homing_and_debounced_display_activity(self):
        printer = FakePrinter()
        display = FakeDisplay()
        printer.objects["display"] = display
        helper = orrery.load_config(FakeConfig(printer, debounce=1.0))

        printer.emit("klippy:ready")
        self.assertEqual(helper.get_status(), {"homing": False, "homing_axes": [], "display_activity": 0.0})

        printer.emit("homing:home_rails_begin", None, [FakeRail("stepper_x")])
        self.assertTrue(helper.get_status()["homing"])
        self.assertEqual(helper.get_status()["homing_axes"], ["x"])
        printer.emit("homing:home_rails_end", None, [FakeRail("stepper_x")])
        self.assertFalse(helper.get_status()["homing"])
        self.assertEqual(helper.get_status()["homing_axes"], [])

        printer.emit("homing:home_rails_begin", None, [FakeRail("stepper_z"), FakeRail("stepper_z1")])
        self.assertEqual(helper.get_status()["homing_axes"], ["z"])
        printer.emit("homing:home_rails_end", None, [FakeRail("stepper_z")])
        self.assertEqual(helper.get_status()["homing_axes"], [])

        display.menu.key_event("up", 10.0)
        self.assertEqual(helper.get_status()["display_activity"], 10.0)
        # Within 1.0s debounce: timestamp stays 10.0, original menu still called.
        display.menu.key_event("up", 10.3)
        self.assertEqual(helper.get_status()["display_activity"], 10.0)
        # After 1.0s debounce: updates to 11.2.
        display.menu.key_event("click", 11.2)
        self.assertEqual(helper.get_status()["display_activity"], 11.2)
        self.assertEqual(len(display.menu.keys), 3)

    def test_led_info_and_set_led_endpoints(self):
        printer = FakePrinter()
        lcd = FakeLedObj(3)
        printer.objects["neopixel LCD"] = lcd
        orrery.load_config(FakeConfig(printer))

        webhooks = printer.objects["webhooks"]
        info_req = FakeWebRequest({"led": "neopixel LCD"})
        webhooks.endpoints["orrery/led_info"](info_req)
        self.assertEqual(info_req.sent, {"led": "neopixel LCD", "count": 3})

        set_req = FakeWebRequest(
            {
                "led": "neopixel LCD",
                "updates": [
                    {"start": 0, "stop": 2, "color": [1.0, 0.5, 0.0, 0.0]},
                    {"start": 2, "stop": 3, "color": [0.0, 0.0, 1.0, 0.0]},
                ],
            }
        )
        webhooks.endpoints["orrery/set_led"](set_req)
        self.assertEqual(set_req.sent, {"ok": True})
        self.assertEqual(lcd.led_helper.transmits, 1)
        self.assertEqual(lcd.led_helper.led_state[0], (1.0, 0.5, 0.0, 0.0))
        self.assertEqual(lcd.led_helper.led_state[1], (1.0, 0.5, 0.0, 0.0))
        self.assertEqual(lcd.led_helper.led_state[2], (0.0, 0.0, 1.0, 0.0))


if __name__ == "__main__":
    unittest.main()
