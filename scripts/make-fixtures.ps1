# Makes the small test files in tests/fixtures with FFmpeg.
# Works in Windows PowerShell 5.1. Running it again overwrites the files.

$ErrorActionPreference = 'Stop'

$ffmpeg = Get-Command ffmpeg -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $ffmpeg) {
    Write-Host 'FFmpeg was not found on PATH. Install it with: winget install --id Gyan.FFmpeg.Essentials --source winget'
    Write-Host 'Then open a new terminal and run this script again.'
    exit 1
}

$out = Join-Path $PSScriptRoot '..\tests\fixtures'
New-Item -ItemType Directory -Force $out | Out-Null

# 1 second of 440 Hz, and 1 second of black 64x64 video.
$tone = @('-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000:duration=1')
$black = @('-f', 'lavfi', '-i', 'color=c=black:size=64x64:rate=25:duration=1')

# The same tone in every channel.
$stereo = @('-af', 'pan=stereo|c0=c0|c1=c0')
$surround = @('-af', 'pan=5.1|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0')

$h264 = @('-c:v', 'libx264', '-pix_fmt', 'yuv420p')

function New-Fixture([string]$Name, [string[]]$Arguments) {
    # "bitexact" leaves out version tags and random numbers, so a second run gives the same files.
    & $ffmpeg.Source -hide_banner -loglevel error -y @Arguments -map_metadata -1 -fflags +bitexact -flags:v +bitexact -flags:a +bitexact (Join-Path $out $Name)
    if ($LASTEXITCODE -ne 0) {
        throw "FFmpeg could not make $Name"
    }
}

New-Fixture 'tone.wav' ($tone + $stereo + @('-c:a', 'pcm_s16le'))
New-Fixture 'tone.mp3' ($tone + $stereo + @('-c:a', 'libmp3lame'))
New-Fixture 'tone.ogg' ($tone + $stereo + @('-c:a', 'libvorbis'))
New-Fixture 'tone.flac' ($tone + $stereo + @('-c:a', 'flac'))
New-Fixture 'tone.m4a' ($tone + $stereo + @('-c:a', 'aac'))
New-Fixture 'tone.opus' ($tone + $stereo + @('-c:a', 'libopus'))
New-Fixture 'tone.mp4' ($black + $tone + $stereo + $h264 + @('-c:a', 'aac'))
New-Fixture 'no-sound.mp4' ($black + $h264 + @('-an'))
New-Fixture 'phone.wav' ($tone + @('-ac', '1', '-ar', '8000', '-c:a', 'pcm_s16le'))
New-Fixture 'surround.wav' ($tone + $surround + @('-c:a', 'pcm_s16le'))

Write-Host "Test files are in $((Resolve-Path $out).Path)"
