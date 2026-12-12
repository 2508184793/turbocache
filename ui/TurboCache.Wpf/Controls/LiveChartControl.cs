using System;
using System.Collections.Generic;
using System.Linq;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Shapes;
using TurboCache.Wpf.Models;

namespace TurboCache.Wpf.Controls
{
    /// <summary>
    /// 原生高性能 WPF 实时监控折线图（按采样时间绘制读写吞吐与累计命中率）
    /// </summary>
    public class LiveChartControl : Canvas
    {
        private int _seconds = 60;
        private List<ThroughputSample> _samples = new List<ThroughputSample>();

        public LiveChartControl()
        {
            ClipToBounds = true;
            Background = new SolidColorBrush(Color.FromRgb(250, 252, 255));
            SizeChanged += (_, __) => Redraw();
        }

        public void SetSamples(List<ThroughputSample> samples, int seconds)
        {
            _seconds = seconds;
            long start = (samples?.LastOrDefault()?.timestamp_sec ?? 0) - seconds;
            _samples = samples?.Where(s => s.timestamp_sec >= start).ToList() ?? new List<ThroughputSample>();
            Redraw();
        }

        private void Redraw()
        {
            Children.Clear();
            double w = ActualWidth;
            double h = ActualHeight;
            if (w < 40 || h < 40) return;

            double padL = 42, padR = 42, padT = 14, padB = 20;
            double plotW = w - padL - padR;
            double plotH = h - padT - padB;
            if (plotW <= 10 || plotH <= 10) return;

            // 网格线
            var gridBrush = new SolidColorBrush(Color.FromRgb(230, 236, 244));
            for (int i = 0; i <= 4; i++)
            {
                double y = padT + plotH * i / 4.0;
                Children.Add(new Line
                {
                    X1 = padL,
                    X2 = padL + plotW,
                    Y1 = y,
                    Y2 = y,
                    Stroke = gridBrush,
                    StrokeThickness = 1
                });
            }

            // 时间轴固定在所选窗口，采样不足时保留左侧空白。
            int divisions = _seconds == 300 ? 5 : (_seconds == 900 || _seconds == 1800 ? 3 : 4);
            if (plotW < 300) divisions = 1;
            for (int i = 0; i <= divisions; i++)
            {
                int age = _seconds * (divisions - i) / divisions;
                var label = new TextBlock
                {
                    Text = age == 0 ? "现在" : age < 60 ? $"{age} 秒前" : $"{age / 60} 分钟前",
                    Foreground = new SolidColorBrush(Color.FromRgb(90, 107, 130)),
                    FontSize = 10,
                    Width = 64,
                    TextAlignment = TextAlignment.Center
                };
                SetLeft(label, padL + plotW * i / divisions - 32);
                SetTop(label, padT + plotH + 3);
                Children.Add(label);
            }

            if (_samples.Count < 2)
            {
                var emptyText = new TextBlock
                {
                    Text = "等待所选任务的读写数据",
                    Foreground = new SolidColorBrush(Color.FromRgb(120, 136, 156)),
                    FontSize = 12
                };
                SetLeft(emptyText, padL + 16);
                SetTop(emptyText, padT + plotH / 2 - 10);
                Children.Add(emptyText);
                return;
            }

            double maxMb = Math.Max(1.0, _samples.Max(s => Math.Max(s.read_mb_s, s.write_mb_s)) * 1.15);

            // 左右 Y 轴刻度标签
            for (int i = 0; i <= 2; i++)
            {
                double ratio = 1.0 - i / 2.0;
                double y = padT + plotH * i / 2.0 - 7;
                var leftLbl = new TextBlock
                {
                    Text = $"{maxMb * ratio:F1}",
                    FontSize = 10,
                    Foreground = new SolidColorBrush(Color.FromRgb(90, 107, 130))
                };
                SetLeft(leftLbl, 4);
                SetTop(leftLbl, y);
                Children.Add(leftLbl);

                var rightLbl = new TextBlock
                {
                    Text = $"{100 * ratio:F0}%",
                    FontSize = 10,
                    Foreground = new SolidColorBrush(Color.FromRgb(16, 137, 62))
                };
                SetLeft(rightLbl, padL + plotW + 6);
                SetTop(rightLbl, y);
                Children.Add(rightLbl);
            }

            long start = _samples.Last().timestamp_sec - _seconds;
            int segmentStart = 0;
            for (int i = 1; i <= _samples.Count; i++)
            {
                if (i < _samples.Count && _samples[i].timestamp_sec - _samples[i - 1].timestamp_sec <= 3)
                    continue;
                DrawSegment(segmentStart, i, start, padL, padT, plotW, plotH, maxMb);
                segmentStart = i;
            }
        }

        private void DrawSegment(int first, int end, long start, double padL, double padT,
                                 double plotW, double plotH, double maxMb)
        {
            var readPts = new PointCollection();
            var writePts = new PointCollection();
            var hitPts = new PointCollection();

            for (int i = first; i < end; i++)
            {
                var s = _samples[i];
                double x = padL + plotW * (s.timestamp_sec - start) / _seconds;
                double yr = padT + plotH * (1.0 - Math.Min(1.0, s.read_mb_s / maxMb));
                double yw = padT + plotH * (1.0 - Math.Min(1.0, s.write_mb_s / maxMb));
                double yh = padT + plotH * (1.0 - Math.Min(1.0, s.hit_rate_percent / 100.0));
                readPts.Add(new Point(x, yr));
                writePts.Add(new Point(x, yw));
                hitPts.Add(new Point(x, yh));
            }

            // 读吞吐蓝线
            Children.Add(new Polyline
            {
                Points = readPts,
                Stroke = new SolidColorBrush(Color.FromRgb(15, 108, 189)),
                StrokeThickness = 2
            });

            // 写吞吐橙线
            Children.Add(new Polyline
            {
                Points = writePts,
                Stroke = new SolidColorBrush(Color.FromRgb(217, 119, 6)),
                StrokeThickness = 2
            });

            // 命中率绿虚线
            Children.Add(new Polyline
            {
                Points = hitPts,
                Stroke = new SolidColorBrush(Color.FromRgb(16, 137, 62)),
                StrokeThickness = 1.8,
                StrokeDashArray = new DoubleCollection { 4, 2 }
            });
        }
    }
}
