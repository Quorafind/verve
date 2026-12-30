"""让 Windows 测试宿主的窗口在创建和重显时置底，不改变其他应用窗口。"""

import ctypes as ct
from ctypes import wintypes as wt
from contextlib import contextmanager
import os
from queue import Queue
import threading


CREATE, SHOW = 0x8000, 0x8002
NO_ACTIVATE = 0x08000000
BOTTOM = 1
POSITION_FLAGS = 0x4000 | 0x0010 | 0x0002 | 0x0001  # 异步、不激活、不移动、不缩放


def place(api, pid, hwnd, event, obj=0, child=0):
    # 只处理测试宿主自己的顶层窗口。销毁、子控件和已复用的句柄都要跳过。
    if not hwnd or obj or child or event not in (CREATE, SHOW):
        return
    owner = wt.DWORD()
    api.GetWindowThreadProcessId(hwnd, ct.byref(owner))
    if owner.value != pid or api.GetAncestor(hwnd, 2) != hwnd:
        return
    style = api.GetWindowLongW(hwnd, -20)
    if not style & NO_ACTIVATE:
        api.SetWindowLongW(hwnd, -20, style | NO_ACTIVATE)
    api.SetWindowPos(hwnd, BOTTOM, 0, 0, 0, 0, POSITION_FLAGS)


def _listen(pid, stop, ready):
    user = ct.WinDLL("user32", use_last_error=True)
    handle, hwnd, dword, long = wt.HANDLE, wt.HWND, wt.DWORD, wt.LONG
    event_fn = ct.WINFUNCTYPE(None, handle, dword, hwnd, long, long, dword, dword)
    window_fn = ct.WINFUNCTYPE(wt.BOOL, hwnd, wt.LPARAM)

    def bind(name, result, *args):
        fn = getattr(user, name)
        fn.restype, fn.argtypes = result, args

    bind("GetWindowThreadProcessId", dword, hwnd, ct.POINTER(dword))
    bind("GetAncestor", hwnd, hwnd, wt.UINT)
    bind("GetWindowLongW", long, hwnd, ct.c_int)
    bind("SetWindowLongW", long, hwnd, ct.c_int, long)
    bind("SetWindowPos", wt.BOOL, hwnd, hwnd, ct.c_int, ct.c_int, ct.c_int, ct.c_int, wt.UINT)
    bind("SetWinEventHook", handle, dword, dword, handle, event_fn, dword, dword, dword)
    bind("UnhookWinEvent", wt.BOOL, handle)
    bind("EnumWindows", wt.BOOL, window_fn, wt.LPARAM)
    bind("PeekMessageW", wt.BOOL, ct.POINTER(wt.MSG), hwnd, wt.UINT, wt.UINT, wt.UINT)
    bind("MsgWaitForMultipleObjectsEx", dword, dword, ct.c_void_p, dword, dword, dword)

    @event_fn
    def changed(_hook, event, window, obj, child, _thread, _time):
        place(user, pid, window, event, obj, child)

    @window_fn
    def existing(window, _):
        place(user, pid, window, SHOW)
        return True

    # WINEVENT_OUTOFCONTEXT。消息循环在采样器中，只订阅本次创建的 PID。
    hook = user.SetWinEventHook(CREATE, SHOW, None, changed, pid, 0, 0)
    if not hook:
        raise ct.WinError(ct.get_last_error())
    try:
        user.EnumWindows(existing, 0)
        ready.put(None)
        msg = wt.MSG()
        while not stop.is_set():
            user.MsgWaitForMultipleObjectsEx(0, None, 100, 0x04FF, 4)
            while user.PeekMessageW(ct.byref(msg), None, 0, 0, 1):
                pass
    finally:
        user.UnhookWinEvent(hook)


@contextmanager
def background_windows(pid):
    if os.name != "nt":
        yield
        return
    if pid <= 0:
        raise ValueError("必须提供本次测试的宿主 PID")
    stop, ready = threading.Event(), Queue()

    def run():
        try:
            _listen(pid, stop, ready)
        except Exception as exc:
            ready.put(exc)

    thread = threading.Thread(target=run, name="benchmark-windows", daemon=True)
    thread.start()
    try:
        error = ready.get(timeout=3)
        if error:
            raise error
        yield
    finally:
        stop.set()
        thread.join(timeout=1)
    if not ready.empty():
        raise ready.get()
