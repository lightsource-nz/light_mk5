# A signing key held only in memory: read from a secret store's command line, served to the build's
# picotool over a named pipe, and zeroed when it is done with. Used by light-sign.ps1.
#
#   ONE BUFFER, NEVER COPIED. PowerShell strings are immutable and cannot be zeroed, and .NET's
# redirected standard output reads through a buffer of its own that the caller cannot reach -- so
# both are avoided. The secret store's output is read unbuffered, straight into a fixed byte array,
# and that array is the one the pipe server writes from and the one that is cleared at the end.
#
#   THE PIPE ANSWERS ONE PROGRAM. It is created for the current user only and as the first instance
# of a fresh random name, so nothing can stand in front of it; and each connection is checked
# against the executable at the other end, so only the build tree's own picotool is given the key.
# Anything else that opens the path -- the SDK comparing keys, ninja checking a dependency, another
# program -- is disconnected without a byte and counted.

$source = @'
using System;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Threading;
using System.Threading.Tasks;

namespace Light {
        public static class SigningKey {
                // A key is a few hundred bytes; the buffer is fixed so that it is never reallocated,
                // which would leave the old copy behind
                public const int Capacity = 16384;

                // Run `exe args`, and read what it writes to standard output into a fresh fixed
                // buffer. Returns the buffer; `length` is how much of it is the secret. On any
                // failure the buffer is cleared before the exception leaves.
                public static byte[] Read(string exe, string[] args, out int length) {
                        var info = new ProcessStartInfo(exe) {
                                RedirectStandardOutput = true,
                                RedirectStandardError = true,
                                UseShellExecute = false,
                        };
                        foreach (var a in args) info.ArgumentList.Add(a);
                        var buffer = new byte[Capacity];
                        length = 0;
                        try {
                                using (var p = Process.Start(info)) {
                                        // the stderr is not secret, and is read concurrently so a
                                        // chatty tool cannot fill its pipe and stall
                                        var stderr = p.StandardError.ReadToEndAsync();
                                        // stdout read unbuffered, never through the reader .NET
                                        // puts in front of it: a FileStream (the wrapper on some
                                        // runtimes) has a buffer of its own that a secret read
                                        // through it would be copied into and left in, so its
                                        // handle is read directly; a pipe stream has none
                                        var stdout = p.StandardOutput.BaseStream;
                                        var file = stdout as FileStream;
                                        var raw = file != null ? new FileStream(file.SafeFileHandle, FileAccess.Read, 0) : stdout;
                                        for (;;) {
                                                int got = raw.Read(buffer, length, Capacity - length);
                                                if (got == 0) break;
                                                length += got;
                                                if (length == Capacity) throw new InvalidOperationException("the secret is larger than " + Capacity + " bytes");
                                        }
                                        p.WaitForExit();
                                        if (p.ExitCode != 0) {
                                                throw new InvalidOperationException(exe + " failed (exit " + p.ExitCode + "): " + stderr.Result.Trim());
                                        }
                                }
                                return buffer;
                        } catch {
                                Clear(buffer);
                                length = 0;
                                throw;
                        }
                }

                public static void Clear(byte[] buffer) {
                        if (buffer != null) CryptographicOperations.ZeroMemory(buffer);
                }
        }

        // Serves `length` bytes of `key` to each connection from `client` (a full path), on a named
        // pipe of a fresh random name, until stopped. Several listeners, so images sealed in
        // parallel are not turned away busy.
        public sealed class KeyServer : IDisposable {
                [DllImport("kernel32.dll", SetLastError = true)]
                static extern bool GetNamedPipeClientProcessId(Microsoft.Win32.SafeHandles.SafePipeHandle pipe, out uint pid);

                const int Listeners = 4;
                readonly byte[] key;
                readonly int length;
                readonly string client;
                readonly CancellationTokenSource stop = new CancellationTokenSource();
                readonly Task[] tasks = new Task[Listeners];
                int served;
                public readonly ConcurrentQueue<string> Refused = new ConcurrentQueue<string>();
                public readonly ConcurrentQueue<string> Errors = new ConcurrentQueue<string>();

                public string Name { get; private set; }
                public string Path { get { return @"\\.\pipe\" + Name; } }
                public int Served { get { return Volatile.Read(ref served); } }

                public KeyServer(byte[] key, int length, string client) {
                        this.key = key;
                        this.length = length;
                        this.client = System.IO.Path.GetFullPath(client);
                        // picotool takes a key's type from its extension
                        Name = "light-signing-" + Guid.NewGuid().ToString("N") + ".pem";
                        // the first instance is made here, so the name is ours before anything
                        // else could see it; the listeners make the rest
                        var first = Create(true);
                        tasks[0] = Task.Run(() => Listen(first));
                        for (int i = 1; i < Listeners; i++) tasks[i] = Task.Run(() => Listen(Create(false)));
                }

                NamedPipeServerStream Create(bool first) {
                        var options = PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly;
                        if (first) options |= PipeOptions.FirstPipeInstance;
                        // room for each listener's replacement alongside it
                        return new NamedPipeServerStream(Name, PipeDirection.Out, 2 * Listeners, PipeTransmissionMode.Byte, options, 0, 0);
                }

                //   EACH INSTANCE SERVES ONE CONNECTION AND IS CLOSED. A client reading to the end
                // sees a closed pipe as the end of the key; a disconnected one it sees as a read
                // error, and picotool rightly refuses a key it could not finish reading. The
                // replacement is made before the old instance is closed, so the name never lapses
                async Task Listen(NamedPipeServerStream pipe) {
                        try {
                                while (!stop.IsCancellationRequested) {
                                        try {
                                                await pipe.WaitForConnectionAsync(stop.Token);
                                        } catch (OperationCanceledException) {
                                                return;
                                        }
                                        try {
                                                string image = ClientImage(pipe);
                                                if (image != null && string.Equals(image, client, StringComparison.OrdinalIgnoreCase)) {
                                                        pipe.Write(key, 0, length);
                                                        pipe.Flush();
                                                        pipe.WaitForPipeDrain();
                                                        Interlocked.Increment(ref served);
                                                } else {
                                                        Refused.Enqueue(image ?? "(unknown process)");
                                                }
                                        } catch (IOException e) {
                                                // the client went away early: nothing was or will be
                                                // given to anyone else
                                                Errors.Enqueue(e.Message);
                                        }
                                        var next = Create(false);
                                        pipe.Dispose();
                                        pipe = next;
                                }
                        } finally {
                                pipe.Dispose();
                        }
                }

                static string ClientImage(NamedPipeServerStream pipe) {
                        uint pid;
                        if (!GetNamedPipeClientProcessId(pipe.SafePipeHandle, out pid)) return null;
                        try {
                                using (var p = Process.GetProcessById((int)pid)) return p.MainModule.FileName;
                        } catch (Exception) {
                                return null;
                        }
                }

                public void Dispose() {
                        stop.Cancel();
                        try { Task.WaitAll(tasks, 5000); } catch (AggregateException) { }
                        stop.Dispose();
                }
        }
}
'@

if (-not ('Light.SigningKey' -as [type])) {
        Add-Type -TypeDefinition $source -Language CSharp
}

#   Fetch a key from 1Password by secret reference (op://vault/item/field), into a fixed buffer.
# --no-newline keeps the bytes exactly as stored; --cache=false keeps the CLI from writing what it
# read to its own cache.
function Read-LightSigningKey {
        param([Parameter(Mandatory)] [string]$Reference)
        $op = Get-Command op -ErrorAction SilentlyContinue
        if (-not $op) {
                throw "the 1Password CLI (op) is not on PATH -- install it and sign in (op signin), or turn on its desktop-app integration"
        }
        $length = 0
        $buffer = [Light.SigningKey]::Read($op.Source, @('read', '--no-newline', '--cache=false', $Reference), [ref]$length)
        #   a PEM private key, or nothing: anything else is the wrong field, and is cleared at once
        #   rather than handed to a build
        $header = [byte[]][char[]]'-----BEGIN '
        $isPem = $length -gt $header.Length
        for ($i = 0; $isPem -and $i -lt $header.Length; $i++) {
                if ($buffer[$i] -ne $header[$i]) { $isPem = $false }
        }
        if (-not $isPem) {
                [Light.SigningKey]::Clear($buffer)
                throw "'$Reference' did not hold a PEM private key (it should start '-----BEGIN'); nothing was kept"
        }
        return [pscustomobject]@{ Buffer = $buffer; Length = $length }
}

Export-ModuleMember -Function Read-LightSigningKey
