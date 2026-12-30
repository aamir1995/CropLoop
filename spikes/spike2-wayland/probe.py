#!/usr/bin/env python3
"""CropLoop Spike 2 probe: Wayland portal surface detection.

Throwaway probe. Answers, per desktop/session it runs in:
  1. What portal interfaces/versions exist (ScreenCast, GlobalShortcuts,
     host Registry)?
  2. Does Registry.Register accept our reverse-DNS app id?
  3. Does ScreenCast CreateSession/SelectSources/Start return streams,
     block on a consent dialog (timeout), or error?
  4. Does GlobalShortcuts CreateSession/BindShortcuts bind our preferred
     triggers, leave them unbound, block on a dialog, or error?

Emits one JSON report (stdout, and --out FILE). Exit 0 if detection
completed -- findings are data, including "portal absent". Non-zero
only if the probe itself is broken.

Python + dbus-next (pure Python, one pip install) instead of Rust/zbus:
this is a throwaway, the portal is plain D-Bus, and CI containers then
need no Rust toolchain or compile time. The product will use ashpd.
"""
import argparse
import asyncio
import json
import os
import platform
import re
import sys
import time
import typing

# dbus-next imports typing.no_type_check_decorator, removed in
# Python 3.15 (Fedora current). Shim it before any dbus_next import;
# if dbus_next still won't import, fall back to dbus-fast, its
# maintained fork with the same API.
if not hasattr(typing, "no_type_check_decorator"):
    typing.no_type_check_decorator = lambda f: f  # noqa: E731
try:
    import dbus_next  # noqa: F401
except ImportError:
    import dbus_fast
    import dbus_fast.aio

    sys.modules["dbus_next"] = dbus_fast
    sys.modules["dbus_next.aio"] = dbus_fast.aio

APP_ID = "io.github.croploop.CropLoop"
PORTAL_DEST = "org.freedesktop.portal.Desktop"
PORTAL_PATH = "/org/freedesktop/portal/desktop"
IFACE_SCREENCAST = "org.freedesktop.portal.ScreenCast"
IFACE_SHORTCUTS = "org.freedesktop.portal.GlobalShortcuts"
IFACE_REGISTRY = "org.freedesktop.host.portal.Registry"
IFACE_REQUEST = "org.freedesktop.portal.Request"
IFACE_SESSION = "org.freedesktop.portal.Session"
IFACE_PROPS = "org.freedesktop.DBus.Properties"
IFACE_INTROSPECT = "org.freedesktop.DBus.Introspectable"
IFACE_DBUS = "org.freedesktop.DBus"

# Per-step timeouts (seconds). Start/BindShortcuts are where a consent
# dialog appears on a real desktop; in headless CI nobody clicks, so a
# timeout there is an expected, reportable finding -- never a hang.
T_CALL = 10
T_DIALOG = 15


def now_ms(start):
    return round((time.monotonic() - start) * 1000)


def unwrap(value):
    """a{sv} result values arrive as Variants; unwrap before use
    where a plain D-Bus type (e.g. object path) is expected."""
    from dbus_next import Variant

    return value.value if isinstance(value, Variant) else value


def jsonable(value):
    """Convert dbus-next values (Variant, tuples, bytes) to JSON-safe."""
    from dbus_next import Variant

    if isinstance(value, Variant):
        return jsonable(value.value)
    if isinstance(value, dict):
        return {str(k): jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [jsonable(v) for v in value]
    if isinstance(value, bytes):
        return value.decode("utf-8", "replace")
    if isinstance(value, (str, int, float, bool)) or value is None:
        return value
    return str(value)


class Step:
    """One probe step: status is ok | timeout | error | unavailable | skipped."""

    def __init__(self, name):
        self.name = name
        self.start = time.monotonic()
        self.data = {"status": "skipped"}

    def finish(self, status, detail=None, **extra):
        self.data = {"status": status, "duration_ms": now_ms(self.start)}
        if detail is not None:
            self.data["detail"] = detail
        self.data.update(extra)
        print(f"[{status:11s}] {self.name}: {detail or ''}", file=sys.stderr)
        return self.data


class Portal:
    def __init__(self, bus):
        self.bus = bus
        self.pending = {}  # request path -> Future[(response_code, results)]
        bus.add_message_handler(self._on_message)

    def _on_message(self, msg):
        from dbus_next import MessageType

        if (
            msg.message_type == MessageType.SIGNAL
            and msg.interface == IFACE_REQUEST
            and msg.member == "Response"
        ):
            fut = self.pending.pop(msg.path, None)
            if fut is not None and not fut.done():
                code = msg.body[0] if msg.body else None
                results = msg.body[1] if len(msg.body) > 1 else {}
                fut.set_result((code, results))

    async def call(self, interface, member, signature="", body=None,
                   dest=PORTAL_DEST, path=PORTAL_PATH, timeout=T_CALL):
        """Raw method call. Returns (error_name_or_None, body_list)."""
        from dbus_next import Message, MessageType

        msg = Message(destination=dest, path=path, interface=interface,
                      member=member, signature=signature, body=body or [])
        reply = await asyncio.wait_for(self.bus.call(msg), timeout)
        if reply.message_type == MessageType.ERROR:
            detail = reply.body[0] if reply.body else ""
            return f"{reply.error_name}: {detail}", []
        return None, reply.body

    def request_path(self, token):
        sender = self.bus.unique_name[1:].replace(".", "_")
        return f"{PORTAL_PATH}/request/{sender}/{token}"

    async def request(self, interface, member, signature, body, token,
                      timeout=T_DIALOG):
        """Portal request/response round trip.

        Returns (outcome, payload) where outcome is
        'responded' | 'timeout' | 'error'. On 'responded', payload is
        (response_code, results_dict); response_code 0=success,
        1=user cancelled, 2=ended some other way.
        """
        path = self.request_path(token)
        fut = asyncio.get_running_loop().create_future()
        self.pending[path] = fut
        try:
            err, _ = await self.call(interface, member, signature, body)
            if err:
                return "error", err
            code, results = await asyncio.wait_for(fut, timeout)
            return "responded", (code, results)
        except asyncio.TimeoutError:
            return "timeout", f"no Response within {timeout}s (consent dialog?)"
        finally:
            self.pending.pop(path, None)

    async def close_session(self, session_handle):
        if session_handle:
            try:
                await self.call(IFACE_SESSION, "Close",
                                path=session_handle, timeout=5)
            except Exception:
                pass


def variant_dict(**kwargs):
    from dbus_next import Variant

    sig = {"s": "s", "u": "u", "b": "b", "i": "i"}
    out = {}
    for key, (type_sig, value) in kwargs.items():
        assert type_sig in sig
        out[key] = Variant(type_sig, value)
    return out


async def probe_environment(report):
    env = {
        "os_release": {},
        "python": platform.python_version(),
        "xdg_current_desktop": os.environ.get("XDG_CURRENT_DESKTOP"),
        "xdg_session_desktop": os.environ.get("XDG_SESSION_DESKTOP"),
        "xdg_session_type": os.environ.get("XDG_SESSION_TYPE"),
        "wayland_display": os.environ.get("WAYLAND_DISPLAY"),
        "display": os.environ.get("DISPLAY"),
        "session_bus_address_set": bool(
            os.environ.get("DBUS_SESSION_BUS_ADDRESS")),
        "app_id": APP_ID,
        "desktop_file_installed": os.path.exists(os.path.expanduser(
            f"~/.local/share/applications/{APP_ID}.desktop")),
        "spike2_session": os.environ.get("SPIKE2_SESSION"),
        "spike2_session_started": os.environ.get("SPIKE2_SESSION_STARTED"),
    }
    try:
        with open("/etc/os-release") as fh:
            for line in fh:
                if "=" in line:
                    k, v = line.strip().split("=", 1)
                    if k in ("ID", "VERSION_ID", "PRETTY_NAME"):
                        env["os_release"][k] = v.strip('"')
    except OSError:
        pass
    report["environment"] = env
    return env


async def run_probe(report):
    try:
        from dbus_next.aio import MessageBus
    except ImportError as exc:
        report["fatal"] = f"dbus-next not installed: {exc}"
        return 1

    await probe_environment(report)
    steps = report["steps"]

    # --- Connect to session bus -------------------------------------
    step = Step("session_bus_connect")
    if not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
        steps["session_bus_connect"] = step.finish(
            "unavailable", "DBUS_SESSION_BUS_ADDRESS not set; no session")
        for name in ("registry_register", "portal_interfaces",
                     "screencast", "global_shortcuts"):
            steps[name] = Step(name).finish(
                "skipped", "no session bus")
        return 0
    try:
        bus = await asyncio.wait_for(MessageBus().connect(), T_CALL)
    except Exception as exc:  # connection refused, bad address, ...
        steps["session_bus_connect"] = step.finish(
            "unavailable", f"{type(exc).__name__}: {exc}")
        for name in ("registry_register", "portal_interfaces",
                     "screencast", "global_shortcuts"):
            steps[name] = Step(name).finish("skipped", "no session bus")
        return 0
    steps["session_bus_connect"] = step.finish(
        "ok", f"unique name {bus.unique_name}")
    portal = Portal(bus)

    # Match rule for portal Response signals (subscribe before calls).
    try:
        await portal.call(
            IFACE_DBUS, "AddMatch", "s",
            [f"type='signal',interface='{IFACE_REQUEST}',member='Response'"],
            dest=IFACE_DBUS, path="/org/freedesktop/DBus")
    except Exception as exc:
        report["fatal"] = f"AddMatch failed (probe bug?): {exc}"
        return 1

    # --- Registry.Register FIRST, before any other portal call ------
    # Plan §6: identity registration must precede app-id-gated portal
    # calls, once per connection. Detection/introspection comes after.
    step = Step("registry_register")
    try:
        err, _ = await portal.call(IFACE_REGISTRY, "Register", "sa{sv}",
                                   [APP_ID, {}])
        if err is None:
            steps["registry_register"] = step.finish(
                "ok", f"registered {APP_ID}")
        elif any(t in err for t in ("UnknownInterface", "UnknownMethod",
                                "ServiceUnknown", "NameHasNoOwner")):
            steps["registry_register"] = step.finish(
                "unavailable",
                f"host Registry absent (portal < 1.20?): {err}")
        else:
            steps["registry_register"] = step.finish("error", err)
    except asyncio.TimeoutError:
        steps["registry_register"] = step.finish(
            "timeout", f"no reply within {T_CALL}s")

    # --- Portal interfaces + versions -------------------------------
    step = Step("portal_interfaces")
    interfaces = {}
    try:
        err, body = await portal.call(IFACE_INTROSPECT, "Introspect")
        if err:
            steps["portal_interfaces"] = step.finish(
                "unavailable", f"portal not reachable: {err}")
        else:
            names = re.findall(r'<interface name="([^"]+)"', body[0])
            for iface in (IFACE_SCREENCAST, IFACE_SHORTCUTS, IFACE_REGISTRY):
                entry = {"present": iface in names, "version": None}
                if entry["present"]:
                    perr, pbody = await portal.call(
                        IFACE_PROPS, "Get", "ss", [iface, "version"])
                    if perr is None and pbody:
                        entry["version"] = jsonable(pbody[0])
                    else:
                        entry["version_error"] = perr
                interfaces[iface] = entry
            steps["portal_interfaces"] = step.finish(
                "ok", f"{len(names)} interfaces on portal object",
                interfaces=interfaces, all_interfaces=names)
    except asyncio.TimeoutError:
        steps["portal_interfaces"] = step.finish(
            "timeout", f"no reply within {T_CALL}s")

    portal_reachable = steps["portal_interfaces"]["status"] == "ok"
    screencast_present = interfaces.get(IFACE_SCREENCAST, {}).get("present")
    shortcuts_present = interfaces.get(IFACE_SHORTCUTS, {}).get("present")
    if not portal_reachable:
        screencast_present = shortcuts_present = False

    # --- ScreenCast: CreateSession -> SelectSources -> Start --------
    steps["screencast"] = await probe_screencast(portal, screencast_present)

    # --- GlobalShortcuts: CreateSession -> BindShortcuts ------------
    steps["global_shortcuts"] = await probe_shortcuts(
        portal, shortcuts_present)

    bus.disconnect()
    return 0


async def probe_screencast(portal, present):
    step = Step("screencast")
    if present is False:
        return step.finish("unavailable", "ScreenCast interface absent")
    sub = {}
    session = None
    try:
        outcome, payload = await portal.request(
            IFACE_SCREENCAST, "CreateSession", "a{sv}",
            [variant_dict(handle_token=("s", "spike2_sc_create"),
                          session_handle_token=("s", "spike2_sc"))],
            "spike2_sc_create", timeout=T_DIALOG)
        sub["create_session"] = {"outcome": outcome}
        if outcome != "responded":
            sub["create_session"]["detail"] = str(payload)
            return step.finish(
                "timeout" if outcome == "timeout" else "error",
                f"CreateSession {outcome}: {payload}", substeps=sub)
        code, results = payload
        sub["create_session"].update(
            response_code=code, results=jsonable(results))
        if code != 0:
            return step.finish("error",
                               f"CreateSession response_code={code}",
                               substeps=sub)
        session = unwrap(results.get("session_handle"))

        outcome, payload = await portal.request(
            IFACE_SCREENCAST, "SelectSources", "oa{sv}",
            [session, variant_dict(
                handle_token=("s", "spike2_sc_select"),
                types=("u", 1),            # 1 = monitor
                multiple=("b", False),
                cursor_mode=("u", 2),      # 2 = embedded
                persist_mode=("u", 2))],   # 2 = persistent (restore token)
            "spike2_sc_select", timeout=T_DIALOG)
        sub["select_sources"] = {"outcome": outcome}
        if outcome != "responded":
            sub["select_sources"]["detail"] = str(payload)
            return step.finish(
                "timeout" if outcome == "timeout" else "error",
                f"SelectSources {outcome}: {payload}", substeps=sub)
        code, results = payload
        sub["select_sources"].update(
            response_code=code, results=jsonable(results))
        if code != 0:
            return step.finish("error",
                               f"SelectSources response_code={code}",
                               substeps=sub)

        outcome, payload = await portal.request(
            IFACE_SCREENCAST, "Start", "osa{sv}",
            [session, "", variant_dict(
                handle_token=("s", "spike2_sc_start"))],
            "spike2_sc_start", timeout=T_DIALOG)
        sub["start"] = {"outcome": outcome}
        if outcome == "timeout":
            sub["start"]["detail"] = str(payload)
            return step.finish(
                "timeout",
                "Start blocked (consent/picker dialog nobody can click "
                "in headless CI, or backend stuck)", substeps=sub)
        if outcome != "responded":
            sub["start"]["detail"] = str(payload)
            return step.finish("error", f"Start {outcome}: {payload}",
                               substeps=sub)
        code, results = payload
        streams = jsonable(unwrap(results.get("streams", [])))
        sub["start"].update(
            response_code=code,
            stream_count=len(streams) if isinstance(streams, list) else None,
            streams=streams,
            restore_token_present=bool(unwrap(results.get("restore_token"))))
        if code == 0 and streams:
            return step.finish(
                "ok", f"Start returned {len(streams)} PipeWire stream(s)",
                substeps=sub)
        return step.finish(
            "error", f"Start response_code={code}, streams={streams}",
            substeps=sub)
    except Exception as exc:
        return step.finish("error", f"{type(exc).__name__}: {exc}",
                           substeps=sub)
    finally:
        await portal.close_session(session)


async def probe_shortcuts(portal, present):
    step = Step("global_shortcuts")
    if present is False:
        return step.finish(
            "unavailable",
            "GlobalShortcuts interface absent (GNOME < 48 backend or "
            "portal too old) -- fallback stop control required")
    sub = {}
    session = None
    try:
        outcome, payload = await portal.request(
            IFACE_SHORTCUTS, "CreateSession", "a{sv}",
            [variant_dict(handle_token=("s", "spike2_gs_create"),
                          session_handle_token=("s", "spike2_gs"))],
            "spike2_gs_create", timeout=T_DIALOG)
        sub["create_session"] = {"outcome": outcome}
        if outcome != "responded":
            sub["create_session"]["detail"] = str(payload)
            return step.finish(
                "timeout" if outcome == "timeout" else "error",
                f"CreateSession {outcome}: {payload}", substeps=sub)
        code, results = payload
        sub["create_session"].update(
            response_code=code, results=jsonable(results))
        if code != 0:
            return step.finish("error",
                               f"CreateSession response_code={code}",
                               substeps=sub)
        session = unwrap(results.get("session_handle"))

        shortcuts = [
            ["pause", variant_dict(
                description=("s", "CropLoop pause/resume recording"),
                preferred_trigger=("s", "CTRL+ALT+SHIFT+p"))],
            ["stop", variant_dict(
                description=("s", "CropLoop stop recording"),
                preferred_trigger=("s", "CTRL+ALT+SHIFT+s"))],
        ]
        outcome, payload = await portal.request(
            IFACE_SHORTCUTS, "BindShortcuts", "oa(sa{sv})sa{sv}",
            [session, shortcuts, "",
             variant_dict(handle_token=("s", "spike2_gs_bind"))],
            "spike2_gs_bind", timeout=T_DIALOG)
        sub["bind_shortcuts"] = {"outcome": outcome}
        if outcome == "timeout":
            sub["bind_shortcuts"]["detail"] = str(payload)
            return step.finish(
                "timeout",
                "BindShortcuts blocked (first-bind dialog nobody can "
                "click in headless CI, or backend stuck)", substeps=sub)
        if outcome != "responded":
            sub["bind_shortcuts"]["detail"] = str(payload)
            return step.finish("error",
                               f"BindShortcuts {outcome}: {payload}",
                               substeps=sub)
        code, results = payload
        bound = {}
        for entry in unwrap(results.get("shortcuts", [])) or []:
            sid, opts = entry[0], entry[1]
            bound[sid] = jsonable(opts.get("trigger_description", ""))
        sub["bind_shortcuts"].update(response_code=code, bound=bound)
        if code != 0:
            return step.finish("error",
                               f"BindShortcuts response_code={code}",
                               substeps=sub)
        unbound = [sid for sid, trig in bound.items() if not trig]
        if bound and not unbound:
            return step.finish("ok", f"bound triggers: {bound}",
                               substeps=sub)
        return step.finish(
            "ok",
            f"BindShortcuts succeeded but unbound (no key assigned): "
            f"{unbound or 'all'}; bound={bound} -- verified-stop-control "
            f"rule must treat these as NOT bound",
            substeps=sub)
    except Exception as exc:
        return step.finish("error", f"{type(exc).__name__}: {exc}",
                           substeps=sub)
    finally:
        await portal.close_session(session)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", help="also write JSON report to this file")
    args = parser.parse_args()

    report = {
        "probe": "croploop-spike2-wayland",
        "app_id": APP_ID,
        "started_at_unix": time.time(),
        "environment": {},
        "steps": {},
    }
    try:
        # Hard watchdog: the probe must never hang a CI job.
        exit_code = asyncio.run(
            asyncio.wait_for(run_probe(report), timeout=120))
    except asyncio.TimeoutError:
        report["fatal"] = "probe watchdog fired at 120s (probe bug)"
        exit_code = 1
    except Exception as exc:
        report["fatal"] = f"unhandled probe error: {type(exc).__name__}: {exc}"
        exit_code = 1

    text = json.dumps(report, indent=2, default=str)
    print(text)
    if args.out:
        with open(args.out, "w") as fh:
            fh.write(text + "\n")
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
