# Native DirectShow filter

This directory contains the Windows 10/11 compatibility implementation. The
DLL uses Microsoft's native C++ DirectShow BaseClasses for COM lifetime, pins,
media negotiation, and allocators. Encoding remains out of process in
`ffmpeg.exe`.

Build on x64 Windows with Visual Studio 2022 Build Tools and a Windows 10/11
SDK:

```cmd
native-filter\build.cmd
native-filter\build\abi_smoke.exe native-filter\build\FFmpegVideoEncoder.dll
native-filter\build\test_graph.exe --list
native-filter\build\rate_control_args.exe
native-filter\build\alpha_color.exe
native-filter\build\color_args.exe
```

The ABI smoke test loads the DLL without registration and repeats the MMD pin
interrogation sequence 3000 times, including `IPin::ConnectedTo` while both
pins are disconnected. `test_graph.exe` is a DirectShow graph diagnostic
harness; `--list` verifies that the system compressor category can be queried,
and its `--raw` mode is safe even when no encoder filter is created. Pass
`--dll <path>` to run a graph against an unregistered build, which is how the
color and container fixes are verified end to end:

```cmd
native-filter\build\test_graph.exe in.avi out.avi --dll native-filter\build\FFmpegVideoEncoder.dll
```

`alpha_color.exe` pins the premultiplied→straight alpha conversion used before
frames reach `ffmpeg.exe`; `color_args.exe` pins the BT.709 conversion, the
colour description, the single-`-vf` rule, and the MP4/tee decision. Both must
print `PASS`.
