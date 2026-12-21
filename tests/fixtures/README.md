# Speech fixture

`jfk-speech.s16le` contains the first three seconds of the
[JFK inaugural address excerpt distributed with whisper.cpp](https://github.com/ggml-org/whisper.cpp/blob/master/samples/jfk.wav).
The [source recording is in the US public domain](https://commons.wikimedia.org/wiki/File:JFK_inaugural_address.ogg).
The test asset is headerless 16 kHz mono signed 16-bit little-endian PCM.

```sh
ffmpeg -i jfk.wav -t 3 -ac 1 -ar 16000 -f s16le jfk-speech.s16le
```
