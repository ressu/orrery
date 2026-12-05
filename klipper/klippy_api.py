"""Typed Protocol definitions for the Klipper / Kalico internal APIs used by `orrery.py`.

Keep this file in sync with upstream Klipper/Kalico (`configfile.ConfigWrapper`, `klippy.Printer`,
`extras/webhooks`, `extras/led.LEDHelper`, `extras/display/display.PrinterDisplay`, and
`extras/display/menu.MenuManager`). `orrery.py` imports these only under `if TYPE_CHECKING:`, so
only `orrery.py` needs to be symlinked into `~/klipper/klippy/extras/`.
"""

from __future__ import annotations

from typing import Any, Callable, Optional, Protocol, Sequence, Tuple, Union

RGBA = Tuple[float, float, float, float]


class WebRequest(Protocol):
    def error(self, msg: str) -> Exception: ...
    def get_str(self, item: str) -> str: ...
    def get(self, item: str) -> Any: ...
    def send(self, data: dict[str, Any]) -> None: ...


class Webhooks(Protocol):
    def register_endpoint(self, path: str, callback: Callable[[WebRequest], None]) -> None: ...


class LEDHelper(Protocol):
    led_count: int
    def _set_color(self, index: Optional[int], color: RGBA) -> None: ...
    def _check_transmit(self, print_time: Optional[float] = ...) -> None: ...


class LedObject(Protocol):
    led_helper: LEDHelper


class DisplayMenu(Protocol):
    def key_event(self, key: str, eventtime: float) -> Any: ...


class Display(Protocol):
    menu: Optional[DisplayMenu]


class Printer(Protocol):
    def register_event_handler(self, event: str, callback: Callable[..., Any]) -> None: ...
    def lookup_object(self, name: str, default: Any = ...) -> Any: ...


class ConfigWrapper(Protocol):
    def get_printer(self) -> Printer: ...
    def getfloat(self, option: str, default: float = ..., minval: Optional[float] = ...) -> float: ...
