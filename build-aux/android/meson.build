# Meson builds the C libraries (GLib, GTK, libadwaita, GStreamer) as
# subprojects; Cargo builds Tributary against them as libtributary.so.
project('tributary', 'c', meson_version: '>= 1.9')
c_libraries = shared_library('c-libraries', 'empty.c', dependencies: [
  dependency('gtk4'), dependency('libadwaita-1'), dependency('gstreamer-1.0')])
custom_target('tributary',
  output: 'libtributary.so',
  command: [find_program('cargo.sh'), meson.project_build_root(), host_machine.cpu_family(), '@OUTPUT@'],
  depends: [c_libraries],
  console: true,
  build_by_default: true,
  build_always_stale: true,
  install: true,
  install_dir: get_option('libdir'),
  install_tag: 'runtime')
