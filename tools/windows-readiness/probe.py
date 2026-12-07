"""Win32 process/window identity and read-only WGL capability evidence."""
import ctypes as c
from ctypes import wintypes as w
import struct

user = c.windll.user32
gdi = c.windll.gdi32
gl = c.windll.opengl32

def api(dll, name, result, *args):
    fn = getattr(dll, name)
    fn.restype, fn.argtypes = result, args
    return fn

def graphics():
    h = api(user, 'CreateWindowExW', w.HWND, w.DWORD,w.LPCWSTR,w.LPCWSTR,w.DWORD,
            c.c_int,c.c_int,c.c_int,c.c_int,w.HWND,w.HMENU,w.HINSTANCE,w.LPVOID)(
            0,'STATIC','OpenGL capability probe',0,0,0,32,32,None,None,None,None)
    dc = api(user,'GetDC',w.HDC,w.HWND)(h)
    # PIXELFORMATDESCRIPTOR, RGBA with a depth buffer.
    pfd = c.create_string_buffer(struct.pack('<HHIBB',40,1,0x25,0,32) + bytes(13) + bytes([24]) + bytes(16))
    fmt = api(gdi,'ChoosePixelFormat',c.c_int,w.HDC,w.LPVOID)(dc,pfd)
    assert fmt and api(gdi,'SetPixelFormat',w.BOOL,w.HDC,c.c_int,w.LPVOID)(dc,fmt,pfd)
    rc = api(gl,'wglCreateContext',w.HANDLE,w.HDC)(dc)
    current = api(gl,'wglMakeCurrent',w.BOOL,w.HDC,w.HANDLE)
    assert rc and current(dc,rc)
    try:
        get = api(gl,'glGetString',c.c_char_p,c.c_uint)
        return {n:get(i).decode() for i,n in [(0x1F00,'vendor'),(0x1F01,'renderer'),(0x1F02,'version')]}
    finally:
        current(None,None)
        api(gl,'wglDeleteContext',w.BOOL,w.HANDLE)(rc)
        api(user,'ReleaseDC',c.c_int,w.HWND,w.HDC)(h,dc)
        api(user,'DestroyWindow',w.BOOL,w.HWND)(h)

def windows(pid):
    rows = []
    callback = c.WINFUNCTYPE(w.BOOL,w.HWND,w.LPARAM)
    @callback
    def collect(handle, unused):
        owner = w.DWORD()
        api(user,'GetWindowThreadProcessId',w.DWORD,w.HWND,c.POINTER(w.DWORD))(handle,c.byref(owner))
        if owner.value == pid and api(user,'IsWindowVisible',w.BOOL,w.HWND)(handle):
            title, cls, rect = c.create_unicode_buffer(512), c.create_unicode_buffer(256), w.RECT()
            for fn,buf in [('GetWindowTextW',title),('GetClassNameW',cls)]:
                api(user,fn,c.c_int,w.HWND,w.LPWSTR,c.c_int)(handle,buf,len(buf))
            assert api(user,'GetWindowRect',w.BOOL,w.HWND,c.POINTER(w.RECT))(handle,c.byref(rect))
            rows.append(dict(pid=pid,hwnd=handle,title=title.value,window_class=cls.value,
                             width=rect.right-rect.left,height=rect.bottom-rect.top))
        return True
    assert api(user,'EnumWindows',w.BOOL,callback,w.LPARAM)(collect,0)
    return rows
