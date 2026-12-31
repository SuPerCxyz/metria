// 额度历史图：单一序列按时间绘制，额度周期之间用 null 点断开，并画重置标记。

import React, { useEffect, useRef } from 'react'
import { Chart } from 'chart.js'
import chartTheme from '../../../chart-theme.json'
import {
  buildQuotaChartSeries,
  formatPercentNumber,
  formatQuotaAxisTime,
  formatQuotaTime,
} from '../../services/quotaFormat'

const DAY_MS = 24 * 60 * 60 * 1000

export default function QuotaChart({ points = [], resets = [], timezone, height = 300, ariaLabel = '额度使用历史' }) {
  const canvasRef = useRef(null)
  const chartRef = useRef(null)
  const series = buildQuotaChartSeries(points)
  const actualPoints = series.filter((point) => point.y !== null)

  useEffect(() => {
    const canvas = canvasRef.current
    let ctx = null
    try {
      ctx = canvas?.getContext?.('2d') || null
    } catch {
      ctx = null
    }
    if (!ctx || actualPoints.length === 0) return undefined
    if (chartRef.current) chartRef.current.destroy()

    const lineColor = chartTheme.palette[0]
    const times = actualPoints.map((point) => point.x)
    const span = Math.max(...times) - Math.min(...times)
    const includeDate = actualPoints.length <= 1 || span > DAY_MS

    const resetMarkers = {
      id: 'quota-reset-markers',
      afterDatasetsDraw(chart) {
        const area = chart.chartArea
        const scale = chart.scales?.x
        if (!area || !scale) return
        const chartContext = chart.ctx
        for (const reset of Array.isArray(resets) ? resets : []) {
          const at = Date.parse(reset?.at || '')
          if (!Number.isFinite(at)) continue
          const x = scale.getPixelForValue(at)
          if (!Number.isFinite(x) || x < area.left || x > area.right) continue
          chartContext.save()
          chartContext.strokeStyle = chartTheme.axisColor
          chartContext.globalAlpha = 0.65
          chartContext.lineWidth = 1
          chartContext.setLineDash(reset.kind === 'early' ? [2, 3] : [6, 4])
          chartContext.beginPath()
          chartContext.moveTo(x, area.top)
          chartContext.lineTo(x, area.bottom)
          chartContext.stroke()
          chartContext.restore()
        }
      },
    }

    chartRef.current = new Chart(ctx, {
      type: 'line',
      data: {
        datasets: [{
          label: '已用额度',
          data: series,
          parsing: false,
          borderColor: lineColor,
          backgroundColor: `${lineColor}${chartTheme.fillAlphaHex}`,
          fill: true,
          tension: 0,
          borderWidth: chartTheme.lineWidth,
          spanGaps: false,
          pointRadius: actualPoints.length <= 1 ? 4 : 2,
          pointHoverRadius: 5,
          pointBackgroundColor: lineColor,
          pointBorderColor: lineColor,
        }],
      },
      options: {
        responsive: true,
        maintainAspectRatio: false,
        animation: false,
        interaction: { mode: 'nearest', intersect: false },
        plugins: {
          legend: { display: false },
          tooltip: {
            filter: (item) => item.raw?.y !== null && item.raw?.y !== undefined,
            callbacks: {
              title: (items) => {
                const raw = items[0]?.raw
                return raw ? formatQuotaTime(new Date(raw.x).toISOString(), timezone, { seconds: true }) : ''
              },
              label: (item) => {
                const raw = item.raw || {}
                const lines = [`已用额度 ${formatPercentNumber(raw.y)}`]
                if (raw.resetsAt) lines.push(`重置时间 ${formatQuotaTime(raw.resetsAt, timezone)}`)
                else if (raw.periodId === 'unknown') lines.push('重置时间未知')
                return lines
              },
            },
          },
        },
        scales: {
          x: {
            type: 'linear',
            grid: { display: false },
            ticks: {
              maxTicksLimit: 6,
              maxRotation: 0,
              color: chartTheme.axisColor,
              font: { size: chartTheme.fontSize },
              callback: (value) => formatQuotaAxisTime(value, timezone, includeDate),
            },
          },
          y: {
            min: 0,
            max: 100,
            grid: { color: chartTheme.gridColor },
            ticks: {
              stepSize: 20,
              color: chartTheme.axisColor,
              font: { size: chartTheme.fontSize },
              callback: (value) => `${value}%`,
            },
          },
        },
      },
      plugins: [resetMarkers],
    })

    return () => {
      if (chartRef.current) {
        chartRef.current.destroy()
        chartRef.current = null
      }
    }
  }, [points, resets, timezone, actualPoints.length])

  return (
    <div style={{ height }}>
      <canvas
        ref={canvasRef}
        role="img"
        aria-label={`${ariaLabel}，共 ${actualPoints.length} 个额度状态点`}
      />
    </div>
  )
}
