import Darwin
import Foundation

// Run one native command under a shared monotonic deadline, with receipts.
//
// Usage:
//   run-with-deadline deadline --seconds N
//   run-with-deadline remaining --deadline-at T [--at-least S]
//   run-with-deadline run [--deadline-at T] [--max-seconds S]
//       --receipt PATH --label NAME [--child-stderr-file PATH] -- argv...

let timeoutExit: Int32 = 124
let reapFailedExit: Int32 = 125
let spawnErrorExit: Int32 = 127
let reapGraceSeconds: Double = 5.0

func monotonicNow() -> Double {
    var ts = timespec()
    if clock_gettime(CLOCK_MONOTONIC, &ts) != 0 {
        fputs("run-with-deadline: clock_gettime(CLOCK_MONOTONIC) failed: \(errno)\n", stderr)
        exit(1)
    }
    return Double(ts.tv_sec) + Double(ts.tv_nsec) / 1_000_000_000.0
}

func isoNow() -> String {
    var ts = timespec()
    clock_gettime(CLOCK_REALTIME, &ts)
    var sec = ts.tv_sec
    var tmVal = tm()
    gmtime_r(&sec, &tmVal)
    let usec = ts.tv_nsec / 1000
    return String(
        format: "%04d-%02d-%02dT%02d:%02d:%02d.%06d+00:00",
        tmVal.tm_year + 1900,
        tmVal.tm_mon + 1,
        tmVal.tm_mday,
        tmVal.tm_hour,
        tmVal.tm_min,
        tmVal.tm_sec,
        usec
    )
}

func round6(_ value: Double) -> Double {
    (value * 1_000_000.0).rounded() / 1_000_000.0
}

func logStderr(_ message: String) {
    fputs("run-with-deadline: \(message)\n", stderr)
    fflush(stderr)
}

struct CommandStarted: Encodable {
    let event = "command_started"
    let label: String
    let argv: [String]
    let pid: Int32
    let deadline_at: Double
    let remaining_at_start_s: Double
    let started_at: String
}

struct Receipt: Encodable {
    let label: String
    let argv: [String]
    let deadline_at: Double
    let remaining_at_start_s: Double
    let started_at: String
    let ended_at: String
    let duration_s: Double
    let status: String
    let pid: Int32?
    let returncode: Int32?
    let timed_out: Bool
    let child_stderr_file: String?
    let max_seconds: Double?
    let bound: String?

    enum CodingKeys: String, CodingKey {
        case label
        case argv
        case deadline_at
        case remaining_at_start_s
        case started_at
        case ended_at
        case duration_s
        case status
        case pid
        case returncode
        case timed_out
        case child_stderr_file
        case max_seconds
        case bound
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(label, forKey: .label)
        try c.encode(argv, forKey: .argv)
        try c.encode(deadline_at, forKey: .deadline_at)
        try c.encode(remaining_at_start_s, forKey: .remaining_at_start_s)
        try c.encode(started_at, forKey: .started_at)
        try c.encode(ended_at, forKey: .ended_at)
        try c.encode(duration_s, forKey: .duration_s)
        try c.encode(status, forKey: .status)
        if let pid { try c.encode(pid, forKey: .pid) } else { try c.encodeNil(forKey: .pid) }
        if let returncode {
            try c.encode(returncode, forKey: .returncode)
        } else {
            try c.encodeNil(forKey: .returncode)
        }
        try c.encode(timed_out, forKey: .timed_out)
        if let child_stderr_file {
            try c.encode(child_stderr_file, forKey: .child_stderr_file)
        } else {
            try c.encodeNil(forKey: .child_stderr_file)
        }
        if let max_seconds {
            try c.encode(max_seconds, forKey: .max_seconds)
        } else {
            try c.encodeNil(forKey: .max_seconds)
        }
        if let bound { try c.encode(bound, forKey: .bound) } else { try c.encodeNil(forKey: .bound) }
    }
}

func encodeCompactJSON<T: Encodable>(_ value: T) -> String {
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.withoutEscapingSlashes]
    guard let data = try? encoder.encode(value), let text = String(data: data, encoding: .utf8) else {
        fputs("run-with-deadline: failed to encode JSON\n", stderr)
        exit(1)
    }
    return text
}

func appendReceipt(_ path: String, _ receipt: Receipt) {
    let line = encodeCompactJSON(receipt)
    let fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0o666)
    if fd >= 0 {
        let data = Array((line + "\n").utf8)
        _ = data.withUnsafeBytes { buf in
            write(fd, buf.baseAddress, buf.count)
        }
        close(fd)
    } else {
        logStderr("failed to write receipt to \(path): \(String(cString: strerror(errno)))")
    }
    logStderr(line)
}

func parseDoubleFlag(_ value: String, flag: String) -> Double {
    guard let parsed = Double(value), parsed.isFinite else {
        logStderr("invalid value for \(flag): \(value)")
        exit(2)
    }
    return parsed
}

func decodeWaitStatus(_ status: Int32) -> Int32 {
    let sig = status & 0x7f
    if sig == 0 {
        return (status >> 8) & 0xff
    }
    if sig != 0x7f {
        return -sig
    }
    return status
}

func waitForExit(pid: pid_t, kq: Int32, registered: Bool, timeoutSeconds: Double) -> Int32? {
    var status: Int32 = 0
    if waitpid(pid, &status, WNOHANG) == pid {
        return status
    }
    if !registered || kq < 0 {
        // Fallback only if kevent registration did not attach: wait immediately or poll briefly.
        let endMono = monotonicNow() + timeoutSeconds
        while true {
            let w = waitpid(pid, &status, WNOHANG)
            if w == pid {
                return status
            }
            if monotonicNow() >= endMono {
                return nil
            }
            usleep(10_000)
        }
    }

    let deadline = monotonicNow() + timeoutSeconds
    var ev = kevent()
    while true {
        let remaining = max(0.0, deadline - monotonicNow())
        let wholeSec = Int(remaining)
        let nsec = Int((remaining - Double(wholeSec)) * 1_000_000_000.0)
        var ts = timespec(tv_sec: wholeSec, tv_nsec: nsec)
        let rc = kevent(kq, nil, 0, &ev, 1, &ts)
        if rc > 0 {
            while true {
                let w = waitpid(pid, &status, 0)
                if w == pid {
                    return status
                }
                if w < 0 && errno == EINTR {
                    continue
                }
                return nil
            }
        }
        if rc == 0 {
            if waitpid(pid, &status, WNOHANG) == pid {
                return status
            }
            return nil
        }
        if errno == EINTR {
            if monotonicNow() >= deadline {
                if waitpid(pid, &status, WNOHANG) == pid {
                    return status
                }
                return nil
            }
            continue
        }
        return nil
    }
}

func cmdDeadline(_ args: [String]) -> Int32 {
    var seconds: Double?
    var i = 0
    while i < args.count {
        switch args[i] {
        case "--seconds":
            guard i + 1 < args.count else {
                logStderr("deadline: --seconds requires a value")
                return 2
            }
            seconds = parseDoubleFlag(args[i + 1], flag: "--seconds")
            i += 2
        default:
            logStderr("deadline: unknown argument \(args[i])")
            return 2
        }
    }
    guard let seconds else {
        logStderr("deadline: --seconds is required")
        return 2
    }
    print(String(format: "%.6f", monotonicNow() + seconds))
    return 0
}

func cmdRemaining(_ args: [String]) -> Int32 {
    var deadlineAt: Double?
    var atLeast: Double = 0.0
    var i = 0
    while i < args.count {
        switch args[i] {
        case "--deadline-at":
            guard i + 1 < args.count else {
                logStderr("remaining: --deadline-at requires a value")
                return 2
            }
            deadlineAt = parseDoubleFlag(args[i + 1], flag: "--deadline-at")
            i += 2
        case "--at-least":
            guard i + 1 < args.count else {
                logStderr("remaining: --at-least requires a value")
                return 2
            }
            atLeast = parseDoubleFlag(args[i + 1], flag: "--at-least")
            i += 2
        default:
            logStderr("remaining: unknown argument \(args[i])")
            return 2
        }
    }
    guard let deadlineAt else {
        logStderr("remaining: --deadline-at is required")
        return 2
    }
    let remaining = deadlineAt - monotonicNow()
    print(String(format: "%.3f", remaining))
    return remaining > atLeast ? 0 : 1
}

@_silgen_name("_NSGetEnviron")
func _NSGetEnviron() -> UnsafeMutablePointer<UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?>

func cmdRun(_ args: [String]) -> Int32 {
    var deadlineAtOpt: Double?
    var maxSecondsOpt: Double?
    var receiptOpt: String?
    var labelOpt: String?
    var childStderrFile: String?
    var argv: [String] = []

    var i = 0
    while i < args.count {
        let arg = args[i]
        if arg == "--" {
            argv = Array(args[(i + 1)...])
            break
        }
        switch arg {
        case "--deadline-at":
            guard i + 1 < args.count else {
                logStderr("run: --deadline-at requires a value")
                return 2
            }
            deadlineAtOpt = parseDoubleFlag(args[i + 1], flag: "--deadline-at")
            i += 2
        case "--max-seconds":
            guard i + 1 < args.count else {
                logStderr("run: --max-seconds requires a value")
                return 2
            }
            maxSecondsOpt = parseDoubleFlag(args[i + 1], flag: "--max-seconds")
            i += 2
        case "--receipt":
            guard i + 1 < args.count else {
                logStderr("run: --receipt requires a value")
                return 2
            }
            receiptOpt = args[i + 1]
            i += 2
        case "--label":
            guard i + 1 < args.count else {
                logStderr("run: --label requires a value")
                return 2
            }
            labelOpt = args[i + 1]
            i += 2
        case "--child-stderr-file":
            guard i + 1 < args.count else {
                logStderr("run: --child-stderr-file requires a value")
                return 2
            }
            childStderrFile = args[i + 1]
            i += 2
        default:
            if arg.hasPrefix("-") {
                logStderr("run: unknown argument \(arg)")
                return 2
            }
            argv = Array(args[i...])
            i = args.count
        }
    }

    guard let receiptPath = receiptOpt, let label = labelOpt else {
        logStderr("run requires --receipt and --label")
        return 2
    }
    if argv.isEmpty {
        logStderr("run requires a command after --")
        return 2
    }
    if deadlineAtOpt == nil && maxSecondsOpt == nil {
        logStderr("run requires --deadline-at, --max-seconds, or both")
        return 2
    }

    let startedAt = isoNow()
    let startedMono = monotonicNow()
    let scopedOnly = (deadlineAtOpt == nil)
    let effectiveDeadlineAt = scopedOnly ? (startedMono + maxSecondsOpt!) : deadlineAtOpt!
    let remaining = effectiveDeadlineAt - startedMono
    var boundHit: String?

    func finish(status: String, pid: Int32?, returncode: Int32?, timedOut: Bool) {
        let endedMono = monotonicNow()
        appendReceipt(
            receiptPath,
            Receipt(
                label: label,
                argv: argv,
                deadline_at: effectiveDeadlineAt,
                remaining_at_start_s: round6(remaining),
                started_at: startedAt,
                ended_at: isoNow(),
                duration_s: round6(endedMono - startedMono),
                status: status,
                pid: pid,
                returncode: returncode,
                timed_out: timedOut,
                child_stderr_file: childStderrFile,
                max_seconds: maxSecondsOpt,
                bound: boundHit
            )
        )
    }

    if remaining <= 0 {
        finish(status: "budget_exhausted", pid: nil, returncode: nil, timedOut: true)
        return timeoutExit
    }

    let waitSeconds = maxSecondsOpt.map { min(remaining, $0) } ?? remaining

    var fileActions: posix_spawn_file_actions_t?
    posix_spawn_file_actions_init(&fileActions)
    defer { posix_spawn_file_actions_destroy(&fileActions) }

    var openedStderrFd: Int32 = -1
    if let childStderrFile {
        openedStderrFd = open(childStderrFile, O_WRONLY | O_CREAT | O_TRUNC, 0o666)
        if openedStderrFd < 0 {
            let errMsg = String(cString: strerror(errno))
            logStderr("\(label) could not open child stderr file \(childStderrFile): \(errMsg)")
            finish(status: "spawn_error", pid: nil, returncode: nil, timedOut: false)
            return spawnErrorExit
        }
        posix_spawn_file_actions_adddup2(&fileActions, openedStderrFd, STDERR_FILENO)
        posix_spawn_file_actions_addclose(&fileActions, openedStderrFd)
    }

    var cArgs: [UnsafeMutablePointer<CChar>?] = argv.map { strdup($0) }
    cArgs.append(nil)
    defer {
        for ptr in cArgs { free(ptr) }
    }

    var pid: pid_t = 0
    let spawnRc = posix_spawnp(&pid, argv[0], &fileActions, nil, &cArgs, _NSGetEnviron().pointee)
    if openedStderrFd >= 0 {
        close(openedStderrFd)
    }
    if spawnRc != 0 {
        let errMsg = String(cString: strerror(spawnRc))
        logStderr("\(label) could not be spawned: \(errMsg)")
        finish(status: "spawn_error", pid: nil, returncode: nil, timedOut: false)
        return spawnErrorExit
    }

    logStderr(
        encodeCompactJSON(
            CommandStarted(
                label: label,
                argv: argv,
                pid: pid,
                deadline_at: effectiveDeadlineAt,
                remaining_at_start_s: round6(remaining),
                started_at: startedAt
            )
        )
    )

    let kq = kqueue()
    var procEventRegistered = false
    if kq >= 0 {
        var change = kevent(
            ident: UInt(pid),
            filter: Int16(EVFILT_PROC),
            flags: UInt16(EV_ADD | EV_ONESHOT),
            fflags: UInt32(NOTE_EXIT),
            data: 0,
            udata: nil
        )
        let regRc = kevent(kq, &change, 1, nil, 0, nil)
        if regRc == 0 {
            procEventRegistered = true
        }
    }
    defer {
        if kq >= 0 { close(kq) }
    }

    var timedOut = false
    var waitStatus: Int32 = 0
    if let done = waitForExit(
        pid: pid,
        kq: kq,
        registered: procEventRegistered,
        timeoutSeconds: waitSeconds
    ) {
        waitStatus = done
    } else {
        timedOut = true
        if scopedOnly {
            boundHit = "scoped"
        } else if let maxSeconds = maxSecondsOpt, maxSeconds < remaining {
            boundHit = "scoped"
        } else {
            boundHit = "deadline"
        }

        _ = kill(pid, SIGTERM)
        if let done = waitForExit(
            pid: pid,
            kq: kq,
            registered: procEventRegistered,
            timeoutSeconds: reapGraceSeconds
        ) {
            waitStatus = done
        } else {
            _ = kill(pid, SIGKILL)
            if let done = waitForExit(
                pid: pid,
                kq: kq,
                registered: procEventRegistered,
                timeoutSeconds: reapGraceSeconds
            ) {
                waitStatus = done
            } else {
                finish(status: "reap_failed", pid: pid, returncode: nil, timedOut: true)
                logStderr("\(label): owned child pid \(pid) did not exit within the reap grace after SIGKILL")
                return reapFailedExit
            }
        }
    }

    let returncode = decodeWaitStatus(waitStatus)
    let statusStr = timedOut ? "timeout" : "exited"
    finish(status: statusStr, pid: pid, returncode: returncode, timedOut: timedOut)
    if timedOut {
        return timeoutExit
    }
    if returncode < 0 {
        return 128 + (-returncode)
    }
    return returncode
}

let allArgs = Array(CommandLine.arguments.dropFirst())
guard let subcommand = allArgs.first else {
    logStderr("usage: run-with-deadline <deadline|remaining|run> ...")
    exit(2)
}

switch subcommand {
case "deadline":
    exit(cmdDeadline(Array(allArgs.dropFirst())))
case "remaining":
    exit(cmdRemaining(Array(allArgs.dropFirst())))
case "run":
    exit(cmdRun(Array(allArgs.dropFirst())))
default:
    logStderr("unknown subcommand: \(subcommand)")
    exit(2)
}
