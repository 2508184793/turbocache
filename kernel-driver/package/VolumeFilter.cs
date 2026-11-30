using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using Microsoft.Win32.SafeHandles;

namespace TurboCache.TestKit
{
    public static class VolumeFilter
    {
        private const uint UpperFilters = 0x12;
        private const uint MultiString = 7;
        private const uint StorageGetDeviceNumber = 0x002D1080;
        private const int SystemCodeIntegrityInformation = 103;
        private const uint CodeIntegrityTestSign = 2;
        private static readonly Guid VolumeInterface = new Guid("53f5630d-b6bf-11d0-94f2-00a0c91efb8b");
        private static readonly Guid VolumeClass = new Guid("71A27CDD-812A-11D0-BEC7-08002BE2092F");
        private const string FilterName = "TurboCacheDrv";

        [StructLayout(LayoutKind.Sequential)]
        private struct DeviceInfo
        {
            public uint Size;
            public Guid ClassGuid;
            public uint DevInst;
            public IntPtr Reserved;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct DeviceInterface
        {
            public uint Size;
            public Guid InterfaceClass;
            public uint Flags;
            public IntPtr Reserved;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct DeviceNumber
        {
            public uint Type;
            public uint Disk;
            public uint Partition;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct CodeIntegrity
        {
            public uint Length;
            public uint Options;
        }

        public sealed class Target
        {
            public string InstanceId { get; internal set; }
            public uint DiskNumber { get; internal set; }
            public uint PartitionNumber { get; internal set; }
            public string[] Filters { get; internal set; }
        }

        public static Target Inspect(string drive)
        {
            return WithTarget(drive, (set, device, target) => target);
        }

        public static bool TestSigningAllowed()
        {
            var info = new CodeIntegrity { Length = (uint)Marshal.SizeOf(typeof(CodeIntegrity)) };
            uint returned;
            return NtQuerySystemInformation(SystemCodeIntegrityInformation, ref info, info.Length, out returned) >= 0
                && (info.Options & CodeIntegrityTestSign) != 0;
        }

        public static string HashFirstUnbufferedRead(string path)
        {
            const uint length = 65536;
            const uint GenericRead = 0x80000000;
            const uint NoBuffering = 0x20000000;
            using (var file = CreateFileW(path, GenericRead, 7, IntPtr.Zero, 3, NoBuffering, IntPtr.Zero))
            {
                if (file.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error());
                IntPtr memory = VirtualAlloc(IntPtr.Zero, new UIntPtr(length), 0x3000, 4);
                if (memory == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error());
                try
                {
                    uint read;
                    if (!ReadFile(file, memory, length, out read, IntPtr.Zero))
                        throw new Win32Exception(Marshal.GetLastWin32Error());
                    if (read != length) throw new InvalidOperationException("The test file must contain at least 64 KiB.");
                    byte[] data = new byte[length];
                    Marshal.Copy(memory, data, 0, data.Length);
                    using (var sha = SHA256.Create())
                        return BitConverter.ToString(sha.ComputeHash(data)).Replace("-", "");
                }
                finally { VirtualFree(memory, UIntPtr.Zero, 0x8000); }
            }
        }

        public static Target SetBinding(string drive, string expectedInstance, uint disk, uint partition, bool attach)
        {
            return WithTarget(drive, (set, device, target) =>
            {
                if (!String.Equals(target.InstanceId, expectedInstance, StringComparison.OrdinalIgnoreCase)
                    || target.DiskNumber != disk || target.PartitionNumber != partition)
                    throw new InvalidOperationException("The source volume identity changed. No filter was modified.");

                bool present = target.Filters.Contains(FilterName, StringComparer.OrdinalIgnoreCase);
                if (attach == present) return target;

                var filters = target.Filters.Where(name => !String.Equals(name, FilterName, StringComparison.OrdinalIgnoreCase)).ToList();
                if (attach) filters.Add(FilterName);
                byte[] data = filters.Count == 0 ? null : Encoding.Unicode.GetBytes(String.Join("\0", filters) + "\0\0");
                if (!SetupDiSetDeviceRegistryPropertyW(set, ref device, UpperFilters, data, (uint)(data == null ? 0 : data.Length)))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                target.Filters = ReadFilters(set, ref device);
                if (target.Filters.Contains(FilterName, StringComparer.OrdinalIgnoreCase) != attach)
                    throw new InvalidOperationException("The device filter property did not contain the expected value.");
                return target;
            });
        }

        private static Target WithTarget(string drive, Func<IntPtr, DeviceInfo, Target, Target> operation)
        {
            if (IntPtr.Size != 8 || drive == null || drive.Length != 2 || drive[1] != ':' ||
                drive[0] < 'A' || drive[0] > 'Z')
                throw new ArgumentException("An x64 process and a drive letter such as F: are required.");

            DeviceNumber source;
            if (!TryDeviceNumber(@"\\.\" + drive, out source) || source.Type != 7 ||
                source.Partition == 0 || source.Partition == UInt32.MaxValue)
                throw new InvalidOperationException("Could not identify a supported disk partition for " + drive);

            Guid interfaceId = VolumeInterface;
            IntPtr set = SetupDiGetClassDevsW(ref interfaceId, null, IntPtr.Zero, 0x12);
            if (set == new IntPtr(-1))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            try
            {
                var matches = new Dictionary<string, DeviceInfo>(StringComparer.OrdinalIgnoreCase);
                for (uint index = 0; ; ++index)
                {
                    var item = new DeviceInterface { Size = (uint)Marshal.SizeOf(typeof(DeviceInterface)) };
                    if (!SetupDiEnumDeviceInterfaces(set, IntPtr.Zero, ref interfaceId, index, ref item))
                    {
                        int error = Marshal.GetLastWin32Error();
                        if (error == 259) break;
                        throw new Win32Exception(error);
                    }
                    uint required;
                    var device = new DeviceInfo { Size = (uint)Marshal.SizeOf(typeof(DeviceInfo)) };
                    SetupDiGetDeviceInterfaceDetailW(set, ref item, IntPtr.Zero, 0, out required, ref device);
                    if (required < 8 || required > 65536)
                        throw new InvalidOperationException("Windows returned an invalid device interface path size.");

                    IntPtr detail = Marshal.AllocHGlobal(checked((int)required));
                    try
                    {
                        Marshal.WriteInt32(detail, 8);
                        if (!SetupDiGetDeviceInterfaceDetailW(set, ref item, detail, required, out required, ref device))
                            throw new Win32Exception(Marshal.GetLastWin32Error());

                        string path = Marshal.PtrToStringUni(IntPtr.Add(detail, 4));
                        DeviceNumber number;
                        if (device.ClassGuid == VolumeClass && TryDeviceNumber(path, out number)
                            && number.Type == source.Type && number.Disk == source.Disk && number.Partition == source.Partition)
                        {
                            var id = new StringBuilder(1024);
                            if (!SetupDiGetDeviceInstanceIdW(set, ref device, id, id.Capacity, IntPtr.Zero))
                                throw new Win32Exception(Marshal.GetLastWin32Error());
                            matches[id.ToString()] = device;
                        }
                    }
                    finally { Marshal.FreeHGlobal(detail); }
                }

                if (matches.Count != 1)
                    throw new InvalidOperationException("Could not map " + drive + " to exactly one present Volume-class PnP device.");

                var match = matches.Single();
                var selected = match.Value;
                var target = new Target
                {
                    InstanceId = match.Key,
                    DiskNumber = source.Disk,
                    PartitionNumber = source.Partition,
                    Filters = ReadFilters(set, ref selected)
                };
                return operation(set, selected, target);
            }
            finally { SetupDiDestroyDeviceInfoList(set); }
        }

        private static string[] ReadFilters(IntPtr set, ref DeviceInfo device)
        {
            uint type, required;
            if (!SetupDiGetDeviceRegistryPropertyW(set, ref device, UpperFilters, out type, null, 0, out required))
            {
                int error = Marshal.GetLastWin32Error();
                if (error == 13 || error == 1168) return new string[0];
                if (error != 122) throw new Win32Exception(error);
            }
            if (required == 0) return new string[0];
            if (required > 65536 || (required & 1) != 0)
                throw new InvalidOperationException("Invalid filter list size.");
            var data = new byte[required];
            if (!SetupDiGetDeviceRegistryPropertyW(set, ref device, UpperFilters, out type, data, (uint)data.Length, out required))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (type != MultiString) throw new InvalidOperationException("Invalid filter list registry type.");
            return Encoding.Unicode.GetString(data, 0, checked((int)required))
                .Split(new[] { '\0' }, StringSplitOptions.RemoveEmptyEntries);
        }

        private static bool TryDeviceNumber(string path, out DeviceNumber number)
        {
            number = new DeviceNumber();
            using (var file = CreateFileW(path, 0, 3, IntPtr.Zero, 3, 0, IntPtr.Zero))
            {
                uint returned;
                return !file.IsInvalid && DeviceIoControl(file, StorageGetDeviceNumber, IntPtr.Zero, 0,
                    out number, (uint)Marshal.SizeOf(typeof(DeviceNumber)), out returned, IntPtr.Zero)
                    && returned == (uint)Marshal.SizeOf(typeof(DeviceNumber));
            }
        }

        [DllImport("kernel32.dll", SetLastError = true, ExactSpelling = true, CharSet = CharSet.Unicode)]
        private static extern SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr security,
            uint creation, uint flags, IntPtr template);

        [DllImport("ntdll.dll", ExactSpelling = true)]
        private static extern int NtQuerySystemInformation(int informationClass, ref CodeIntegrity info,
            uint length, out uint returned);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool DeviceIoControl(SafeFileHandle device, uint code, IntPtr input, uint inputLength,
            out DeviceNumber output, uint outputLength, out uint returned, IntPtr overlapped);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern IntPtr VirtualAlloc(IntPtr address, UIntPtr size, uint allocation, uint protect);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool VirtualFree(IntPtr memory, UIntPtr size, uint freeType);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool ReadFile(SafeFileHandle file, IntPtr memory, uint count, out uint read, IntPtr overlapped);

        [DllImport("setupapi.dll", SetLastError = true, ExactSpelling = true, CharSet = CharSet.Unicode)]
        private static extern IntPtr SetupDiGetClassDevsW(ref Guid cls, string enumerator, IntPtr owner, uint flags);

        [DllImport("setupapi.dll", SetLastError = true)]
        private static extern bool SetupDiEnumDeviceInterfaces(IntPtr set, IntPtr device, ref Guid cls, uint index,
            ref DeviceInterface item);

        [DllImport("setupapi.dll", SetLastError = true, ExactSpelling = true)]
        private static extern bool SetupDiGetDeviceInterfaceDetailW(IntPtr set, ref DeviceInterface item,
            IntPtr detail, uint size, out uint required, ref DeviceInfo device);

        [DllImport("setupapi.dll", SetLastError = true, ExactSpelling = true, CharSet = CharSet.Unicode)]
        private static extern bool SetupDiGetDeviceInstanceIdW(IntPtr set, ref DeviceInfo device, StringBuilder id,
            int size, IntPtr required);

        [DllImport("setupapi.dll", SetLastError = true, ExactSpelling = true)]
        private static extern bool SetupDiGetDeviceRegistryPropertyW(IntPtr set, ref DeviceInfo device, uint property,
            out uint type, [Out] byte[] data, uint size, out uint required);

        [DllImport("setupapi.dll", SetLastError = true, ExactSpelling = true)]
        private static extern bool SetupDiSetDeviceRegistryPropertyW(IntPtr set, ref DeviceInfo device, uint property,
            byte[] data, uint size);

        [DllImport("setupapi.dll", SetLastError = true)]
        private static extern bool SetupDiDestroyDeviceInfoList(IntPtr set);
    }
}
