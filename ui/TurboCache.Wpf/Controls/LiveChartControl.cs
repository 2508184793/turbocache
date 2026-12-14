using System;
using System.Collections.Generic;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Shapes;
using TurboCache.Wpf.Models;

namespace TurboCache.Wpf.Controls
{
    /// <summary>
    /// 原生高性能 WPF 实时监控折线图（按采样时间绘制读写吞吐与分时命中率）
    /// </summary>
    public class LiveChartControl : Canvas
    {
        private int _seconds = 60;
        private List<ThroughputSample> _samples;
        private readonly TextBlock[] _scale = new TextBlock[3];
        private readonly TextBlock _empty = new TextBlock
        {
            Text = "等待所选任务的读写数据", FontSize = 12,
            Foreground = new SolidColorBrush(Color.FromRgb(120, 136, 156))
        };
        private readonly Path _read = new Path { Stroke = new SolidColorBrush(Color.FromRgb(15, 108, 189)), StrokeThickness = 2 };
        private readonly Path _write = new Path { Stroke = new SolidColorBrush(Color.FromRgb(217, 119, 6)), StrokeThickness = 2 };
        private readonly Path _hit = new Path
        {
            Stroke = new SolidColorBrush(Color.FromRgb(16, 137, 62)),
            StrokeThickness = 1.8, StrokeDashArray = new DoubleCollection { 4, 2 }
        };

        public LiveChartControl()
        {
            ClipToBounds = true;
            Background = new SolidColorBrush(Color.FromRgb(250, 252, 255));
            SizeChanged += (_, __) => Redraw(true);
        }

        public void SetSamples(List<ThroughputSample> samples, int seconds)
        {
            bool relayout = _seconds != seconds;
            _seconds = seconds;
            _samples = samples;
            Redraw(relayout);
        }

        private void Redraw(bool relayout)
        {
            const double padL = 42, padR = 42, padT = 14, padB = 20;
            double plotW = ActualWidth - padL - padR;
            double plotH = ActualHeight - padT - padB;
            if (relayout) Children.Clear();
            if (plotW <= 10 || plotH <= 10) return;
            if (Children.Count == 0) BuildAxes(padL, padT, plotW, plotH);

            int count = _samples?.Count ?? 0;
            long start = count == 0 ? 0 : _samples[count - 1].timestamp_sec - _seconds;
            int firstIndex = 0;
            while (firstIndex < count && _samples[firstIndex].timestamp_sec < start) firstIndex++;
            bool empty = count == firstIndex;
            _empty.Visibility = empty ? Visibility.Visible : Visibility.Collapsed;
            if (empty)
            {
                _read.Data = _write.Data = _hit.Data = null;
                foreach (var label in _scale) label.Text = "";
                return;
            }

            double maxMb = 1;
            for (int i = firstIndex; i < count; i++)
                maxMb = Math.Max(maxMb, 1.15 * Math.Max(_samples[i].read_mb_s, _samples[i].write_mb_s));
            for (int i = 0; i < 3; i++) _scale[i].Text = (maxMb * (1 - i / 2.0)).ToString("F1");

            var reads = new StreamGeometry();
            var writes = new StreamGeometry();
            var hits = new StreamGeometry();
            using (var r = reads.Open())
            using (var w = writes.Open())
            using (var h = hits.Open())
            {
                for (int i = firstIndex; i < count; i++)
                {
                    var sample = _samples[i];
                    bool first = i == firstIndex || sample.timestamp_sec - _samples[i - 1].timestamp_sec > 3;
                    double x = padL + plotW * (sample.timestamp_sec - start) / _seconds;
                    Plot(r, first, x, padT + plotH * (1 - sample.read_mb_s / maxMb));
                    Plot(w, first, x, padT + plotH * (1 - sample.write_mb_s / maxMb));
                    if (sample.read_bytes > 0 && sample.timestamp_sec > start)
                    {
                        bool newRun = first || _samples[i - 1].read_bytes == 0 ||
                            _samples[i - 1].timestamp_sec <= start;
                        double y = padT + plotH * (1 - Math.Min(1, sample.hit_rate_percent / 100));
                        // A single read between idle periods should still be visible.
                        if (newRun) Plot(h, true, Math.Max(padL, x - 2), y);
                        Plot(h, false, x, y);
                    }
                }
            }
            reads.Freeze();
            writes.Freeze();
            hits.Freeze();
            _read.Data = reads;
            _write.Data = writes;
            _hit.Data = hits;
        }

        private static void Plot(StreamGeometryContext context, bool first, double x, double y)
        {
            var point = new Point(x, y);
            if (first) context.BeginFigure(point, false, false);
            else context.LineTo(point, true, false);
        }

        private void BuildAxes(double padL, double padT, double plotW, double plotH)
        {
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

            SetLeft(_empty, padL + 16);
            SetTop(_empty, padT + plotH / 2 - 10);
            Children.Add(_empty);

            // 左右 Y 轴刻度标签
            for (int i = 0; i <= 2; i++)
            {
                double ratio = 1.0 - i / 2.0;
                double y = padT + plotH * i / 2.0 - 7;
                var leftLbl = new TextBlock
                {
                    Text = "",
                    FontSize = 10,
                    Foreground = new SolidColorBrush(Color.FromRgb(90, 107, 130))
                };
                SetLeft(leftLbl, 4);
                SetTop(leftLbl, y);
                _scale[i] = leftLbl;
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

            Children.Add(_read);
            Children.Add(_write);
            Children.Add(_hit);
        }
    }
}
