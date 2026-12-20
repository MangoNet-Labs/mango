# Copyright (c) MangoNet Labs Ltd.
# SPDX-License-Identifier: Apache-2.0

# Check the Narwhal schema before starting a native Windows build.
$ErrorActionPreference = 'Stop'
$compiler = if ($env:PROTOC) {
    if ([System.IO.Path]::GetExtension($env:PROTOC) -ne '.exe' -or
        -not (Test-Path -LiteralPath $env:PROTOC -PathType Leaf)) {
        throw 'Set PROTOC to the full path to protoc.exe or unset it to search PATH.'
    }
    (Get-Item -LiteralPath $env:PROTOC).FullName
} else {
    $command = Get-Command protoc.exe -CommandType Application -ErrorAction SilentlyContinue
    if (-not $command) {
        throw 'Cannot find protoc.exe on PATH. Set PROTOC to its full path.'
    }
    $command.Source
}

Push-Location -LiteralPath (Join-Path $PSScriptRoot '..\types')
try {
    $options = @('--proto_path=proto')
    if ($env:PROTOC_INCLUDE) {
        if (-not (Test-Path -LiteralPath $env:PROTOC_INCLUDE -PathType Container)) {
            throw 'PROTOC_INCLUDE must point to an include directory.'
        }
        $options += "--proto_path=$env:PROTOC_INCLUDE"
    }

    $descriptor = [System.IO.Path]::GetTempFileName()
    try {
        & $compiler @options "--descriptor_set_out=$descriptor" 'proto/narwhal.proto'
        if ($LASTEXITCODE -ne 0 -or (Get-Item -LiteralPath $descriptor).Length -eq 0) {
            throw 'protoc failed to generate the Narwhal descriptor.'
        }
        Write-Output "Narwhal schema compiled successfully with $compiler"
    } finally {
        Remove-Item -LiteralPath $descriptor -Force
    }
} finally {
    Pop-Location
}
