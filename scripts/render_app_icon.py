#!/usr/bin/env python3
"""Rebuild the PNG from its SVG using the desktop's librsvg and Cairo."""
import ctypes as c
from ctypes.util import find_library
from pathlib import Path

def function(library, name, result, *arguments):
    call = getattr(library, name)
    call.restype = result
    call.argtypes = arguments
    return call

class Rectangle(c.Structure):
    _fields_ = [(name, c.c_double) for name in ("x", "y", "width", "height")]

svg = c.CDLL(find_library("rsvg-2"))
cairo = c.CDLL(find_library("cairo"))
gobject = c.CDLL(find_library("gobject-2.0"))
load = function(svg, "rsvg_handle_new_from_file", c.c_void_p, c.c_char_p, c.c_void_p)
render = function(svg, "rsvg_handle_render_document", c.c_int, c.c_void_p, c.c_void_p, c.POINTER(Rectangle), c.c_void_p)
create_surface = function(cairo, "cairo_image_surface_create", c.c_void_p, c.c_int, c.c_int, c.c_int)
create_context = function(cairo, "cairo_create", c.c_void_p, c.c_void_p)
write_png = function(cairo, "cairo_surface_write_to_png", c.c_int, c.c_void_p, c.c_char_p)
destroy_context = function(cairo, "cairo_destroy", None, c.c_void_p)
destroy_surface = function(cairo, "cairo_surface_destroy", None, c.c_void_p)
unref = function(gobject, "g_object_unref", None, c.c_void_p)

assets = Path(__file__).resolve().parent.parent / "assets" / "images"
handle = load(str(assets / "app_icon.svg").encode(), None)
if not handle:
    raise RuntimeError("Cannot load app_icon.svg")
surface = create_surface(0, 256, 256)
context = create_context(surface)
try:
    if not render(handle, context, c.byref(Rectangle(0, 0, 256, 256)), None):
        raise RuntimeError("Cannot render app_icon.svg")
    if write_png(surface, str(assets / "app_icon.png").encode()) != 0:
        raise RuntimeError("Cannot write app_icon.png")
finally:
    destroy_context(context)
    destroy_surface(surface)
    unref(handle)
