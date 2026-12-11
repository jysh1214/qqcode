# qqcode

Carries a file from one machine to another through a screen and a camera. `qqcode-show` writes a web page
that puts the file on the screen, `qqcode` reads it from the frames of a camera and writes it. Written in
Rust; the frames come through OpenCV.

1. Where the file is, write the page with `qqcode-show` and open it in a browser: it begins on a start
   screen.
2. Where the camera is, point it at that browser and start `qqcode`.
3. When `qqcode` says that it has the start screen in view, press `enter` on the page.
4. `qqcode` ends by itself when the file is whole. Both programs print the SHA-256 and the MD5 of the file,
   to be compared.

## Building

Needed on the machine: FFmpeg development files, `cmake` (and `ninja` if available), and `clang` with its
libclang.

```sh
git submodule update --init --depth 1
cargo build --release
```

OpenCV is not taken from the system: the first build compiles the checkout in `third_party/opencv`, which
takes a minute or two, see [third_party/README.md](third_party/README.md).

To have the two programs on the `PATH`:

```sh
cargo install --path . --locked
```

That puts `qqcode` and `qqcode-show` into `~/.cargo/bin`, built from the versions that `Cargo.lock` names.
They load OpenCV from `third_party/_install` in this checkout, so the checkout has to stay where it is.

### Environment variables

Environment variables read by the OpenCV build:

| Variable | Meaning |
| --- | --- |
| `CMAKE` | cmake executable, default `cmake` |
| `CMAKE_PREFIX_PATH` | extra prefixes to search, e.g. an FFmpeg outside the system directories |
| `QQCODE_OPENCV_CMAKE_ARGS` | extra arguments for OpenCV's CMake configuration |

## Usage

The examples show and read the two files in `assets/`: `sample.txt`, 3758 bytes of text, and `sample.bin`,
65536 bytes.

```sh
qqcode > sample.txt                                      # camera 0
qqcode 2 -o sample.bin --preview                         # camera 2, with a view of what it sees
qqcode -o sample.bin --check sample.bin.checksums.txt    # held against the checksums from qqcode-show
qqcode --threads 4 --buffer 64 > sample.bin              # on a machine with little memory
qqcode --camera-size 1280x720 > sample.bin               # smaller frames
qqcode --camera-rate 60 > sample.bin                     # a camera that has sixty frames a second
qqcode -o sample.bin --watch seen                        # with a record of how the reading went
qqcode -o sample.bin --rest-every 30 --rest-for 5        # a camera that gets warm: five minutes off in 35
qqcode recording.mp4 > sample.bin                        # a video of the show instead of a camera
qqcode 'frame_%04d.png' > sample.bin                     # or pictures of it
```

- The file goes to the standard output, or to the file that `-o` names. Nothing of it is written before it
  is whole and its checksum is right.
- With `-o sample.bin` the file is put together on disk as it arrives, in `sample.bin.part`, which a file
  that is larger than the memory needs. A run that is stopped leaves that where it is, and the same command
  goes on with it.
- The page may be written anew meanwhile with another `--scale`, `--shape` or `--code`, for a matrix
  that the camera reads better: the run that comes to it goes on with what there is of the file, and says
  how much of it that is. A frame of another matrix holds other bytes of the file, so only those of its
  frames count as there whose bytes had all arrived, and the sums of the frames before are dropped: of a
  file that was a tenth there, some tenth less. So it is when the page changes while it is read. This is
  for a file that is put together on disk; one that is kept in memory begins anew.
- A run that ends before such a file is whole says what is lacking, as something to tell the page:
  `4x2 5x5 18 20-22`. Those are the parts of the file that are not whole, as the page counts them, and how
  much of each: `p` on the page takes it, and the page shows that and nothing else from then on, see
  [below](#the-web-page). Without it the page goes on with the whole file, most of which has arrived.
- `--check sample.bin.checksums.txt` holds the file against the checksums that `qqcode-show` writes next to
  its page, megabyte by megabyte.
- `--preview` shows what the camera sees, for pointing it, with the pixels that a tile gets and how fast
  the file arrives; `q` quits.
- `--rest-every 30` lets the camera rest after every 30 minutes of taking frames, for the five minutes that
  `--rest-for` says unless it says otherwise. A webcam that gets warm over the hours of a long file takes
  frames that are less sharp, and is read worse and worse until it has cooled down: `--watch` shows that
  as a share of tiles put right that climbs while the corners of the matrix stay where they are. The
  camera is switched off while it rests. The page goes on meanwhile, so what it shows then is missed and
  comes back with the rounds after the first, which takes them longer.
- `--watch seen` keeps a record of the run in the directory `seen`, for finding out afterwards why the
  reading got better or worse over the hours: every minute a line in `seen/watch.log`, and the two frames
  that the camera took after it as pictures, some 2 MB each. A line says how many frames showed the page,
  how many of those were read, how many tiles in a hundred were put right in them, and where the corners
  of the matrix were:
  `2026-11-29 14:45:08 UTC | 1800 frames, 1794 with the page, 902 read, 897 new | 9.4 % put right, 13.1 %
  at most | 8.7 px a tile | corners (33,235) (1210,188) (1244,852) (35,873) | the frames after it:
  20261129-144508-1.png, 20261129-144508-2.png`.
- `--camera-rate` is how many frames a second the camera is asked for, 30 unless it says otherwise. A
  camera gives the nearest rate that it has at its size, and `qqcode` says which when it starts:
  `camera 0: 1280x960 frames, 30 a second`. The page can be no faster than the camera lets it: the rule
  of thumb for `--rate` of `qqcode-show` is below.

`qqcode --help` lists every option.

## The web page

```sh
qqcode-show assets/sample.txt --html show.html                       # 176x99 tiles, 15 frames a second
qqcode-show assets/sample.bin --html show.html --scale 16 --rate 12  # more tiles, for a sharp camera
qqcode-show assets/sample.bin --html show.html --rate 7              # for a camera at 15 frames a second
qqcode-show assets/sample.bin --html show.html --shape classic       # for a camera with frames of 4:3
qqcode-show assets/sample.bin --html show.html --code ldpc           # for tiles that the camera hardly reads
qqcode-show sample.bin.checksums.txt --html list.html --no-check     # the checksums, to go ahead of the file
```

The page shows a matrix of coloured tiles, frame after frame without end: 10 kB of the file in a frame and
151 kB a second by default. Any frames that are enough make the file, so one that the camera misses costs
nothing.

**What a file arrives fastest by: a matrix that fills the frames of the camera from edge to edge.** How
well a tile is read goes by how many pixels of the camera it gets, and a matrix that fills the frame gives
its tiles all the pixels there are. Two things make it so:

- The page on the whole screen, with `f`, and without its notes, with `h`. A matrix is shown at its own
  size or at a whole multiple of it; one that the window has no room for is shown smaller than that, its
  tiles no longer whole pixels, and is not read.
- The camera where the matrix just fills its frame, the left and right edges of the one at those of the
  other. `qqcode --preview` shows the frame, and how many pixels a tile gets in it.

With that, `--scale` is raised for as long as the file arrives faster. The preview says how much of a
frame had to be put right, and how fast the file arrives; a matrix of too many tiles is not read at all.
A wide matrix fills a frame of 4:3 from left to right and leaves a quarter of it unused, which a matrix
of `--shape classic` does not. What one webcam read most by is [below](#measured-with-a-webcam).

**What a frame is put right by: `--code`.** A camera misreads some of the tiles of a frame, and the frame
has what puts them right: Reed-Solomon check bytes, `--code rs`, unless the page is written with `--code
ldpc` for a low-density parity-check code. That one holds four in a hundred less of the file in a frame,
takes more to compute, and reads a frame of which about three times as many tiles are misread. It is for a
matrix of as many tiles as the camera can just tell apart, where frames with check bytes are lost, and
check bytes are for a matrix that the camera reads well. `qqcode` reads either and is not told which: it
finds out from the first frame.

**The rule of thumb for `--rate`: half of the frames a second that the camera takes.** That is 7 for a
camera at 15, 15 for one at 30 and 30 for one at 60; `qqcode` says what the camera takes when it starts,
and `--camera-rate` asks it for more. A frame of the page has to be caught whole, and a page that is
faster than that is caught while it changes. Where some frames are read and many are missed, the page is
too fast for the camera: `-` on the page slows it down and `+` finds how fast it can go, without the page
being written again.

**What a reader still lacks: `p`.** The page cannot know what the camera caught of it. Left alone it goes
on in rounds: the first shows the file part by part, with the frames to spare that `--spare` says, and the
rounds after it show a tenth as much of every part, whether that part has arrived or not. A page that was
opened anew begins with its first round again. So when much of a file is there and the rest is slow to
come, `qqcode` is stopped and says what is lacking, `p` on the page opens a line to type that into, and
`enter` has the page show those parts alone:

```
6 of the 73 parts of the file are not whole; the page shows what is lacking and nothing else, and more of
the parts that lack more, once it is told so: press p on it and type
4x2 5x5 7-8x9 18 20
```

`7-8` are the parts 7 and 8, and `x9` gives each of them nine shares where a part without it has one: a
part that lacks more is shown more, so that all are whole at about the same time. What the page shows of
them are frames that it has not shown before, so every one that is read is of use until its part is whole,
and the same `qqcode` command goes on with them. The parts take turns of some seconds each, in rounds that
do not begin at the same place twice: a camera that rests at regular times, with `--rest-every`, does not
miss the same parts in every round. An empty line after `p` is the whole file again, from its start, and
`escape` leaves all as it was.

Keys on the page: `enter` or `space` start and pause, `+` and `-` change the frames a second, `g` goes back
to the start screen, `p` takes the parts to show, `f` takes the whole screen, `h` hides the notes.

Next to the page `qqcode-show` writes the checksums of the file, `sample.bin.checksums.txt` for
`assets/sample.bin`, for `qqcode --check`. That list has to be where the camera is before the file, and it is
a file like any other, so it can go the same way first: `--no-check` writes its page alone, without the
checksums of the list next to it. A page holds the file that it shows up to 64 MB; the page of a longer file
asks for the file when it is opened.

`qqcode-show --help` lists every option.

## Measured with a webcam

What arrived of a file a second, by camera and by what was done to get it:

| Camera | Heuristic | kB/s |
| --- | --- | --- |
| Logitech webcam (USB 046d:081b), 1280x960 | `qqcode-show assets/sample.bin --html show.html --code ldpc --scale 10 --rate 15`<br>`qqcode -o sample.bin --camera-rate 30 --preview --rest-every 10 --rest-for 1` | over 100 |

## Tests

```
cargo test
```

It needs neither a camera nor a browser. Some tests run the script of the page in `deno`, and pass without
it.
