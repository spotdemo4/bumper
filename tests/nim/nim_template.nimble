# Package

version       = "0.21.1"
author        = "trev"
description   = "nim template"
license       = "MIT"
srcDir        = "src"
bin           = @["nim_template"]

# Dependencies

requires "nim >= 2.0.0"
requires "results == 0.21.1"

# Tasks

task release, "Build a release binary":
  exec "nim c -d:release src/nim_template.nim"
